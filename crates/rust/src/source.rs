//! each package's source in the store. a registry crate is a fixed-output derivation that
//! downloads its `.crate` by the checksum `Cargo.lock` holds, unpacked later by a unit of the
//! plan. every other package, the workspace's own, a path dependency or a git one Cargo has
//! checked out, is read from disk and added by content, so two checkouts of the same files give
//! the same path whatever directory they're in.
//!
//! a package's source holds what its compiles and build scripts may read, and nothing else Git
//! doesn't track: the package's files Git tracks, less `target`, hidden entries and nested
//! packages, and every existing file rustc can reach from the package's crate roots, wherever it
//! is (see [`crate::scan`]), so a new module, included file or crate root is built before it's
//! tracked. a directory Git doesn't know is listed whole, by the same rule. which of these files a
//! unit actually read decides when it's built again, not the source's store path; how, and what
//! hashing a source costs, is in docs/architecture/rust-sources.md. for a build that may run in
//! the owned sandbox, each source read from disk is also kept as a tree, which [`trees`] owns.

mod trees;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use shikumi_derivation::{
    Derivation, FixedHash, Hashing, Ingestion, Leaf, Outputs, References, Sha256, SourceAddress,
    StoreDir, StoreName, StorePath, dump_tree,
};
use shikumi_engine::{Input, Tree};
use shikumi_parallel::rayon::prelude::*;
use shikumi_rust_builder::{normalize, relative};
use shikumi_stat::{Boot, Fresh, Seen, StatCache};
use shikumi_trace::{Release, SpanId, Step, Trace};

use crate::lock::{Key, Lock};
use crate::metadata::{Metadata, Origin};
use crate::scan::{Name, Scanner};
use crate::{RustError, Toolchain};

/// where a package's source is.
#[derive(Debug, Clone)]
pub(crate) enum Source {
    /// added by content: the package's directory is `rel` inside `path`, whose files are `files`.
    Store {
        path: StorePath,
        rel: String,
        files: Arc<Files>,
    },
    /// a registry crate's `.crate` file, which a unit of the plan unpacks.
    Crate { file: StorePath },
}

/// what one file of a source is, as its units' reads are checked against it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Entry {
    File { digest: Sha256, executable: bool },
    Symlink { target: String },
}

/// a source's files, by their paths from its root.
#[derive(Debug, Default)]
pub(crate) struct Files(BTreeMap<String, Entry>);

impl FromIterator<(String, Entry)> for Files {
    fn from_iter<I: IntoIterator<Item = (String, Entry)>>(entries: I) -> Self {
        Self(entries.into_iter().collect())
    }
}

impl Files {
    pub(crate) fn get(&self, path: &str) -> Option<&Entry> {
        self.0.get(path)
    }

    /// every file under the directory `prefix`, which is the root when empty.
    pub(crate) fn under<'a>(
        &'a self,
        prefix: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a Entry)> {
        // `/` sorts right after `.` and before every other character a path holds past it, so
        // `prefix/` starts the range of the directory's files and `prefix0` ends it.
        let range = if prefix.is_empty() {
            self.0.range::<str, _>(..)
        } else {
            let (from, to) = (format!("{prefix}/"), format!("{prefix}0"));
            self.0.range::<str, _>((
                std::ops::Bound::Included(from.as_str()),
                std::ops::Bound::Excluded(to.as_str()),
            ))
        };
        range.map(|(path, entry)| (path.as_str(), entry))
    }
}

/// how crates.io's crates are recorded in `Cargo.lock`, whatever protocol fetched them (Cargo
/// 1.99.0 and 1.100.0 `CRATES_IO_INDEX`, `src/sources/registry/mod.rs`).
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// where a workspace's sources' caches live under its root `root`: the stat cache and the NAR
/// hashes.
fn caches(root: impl AsRef<Path>) -> PathBuf {
    shikumi_outputs::worktree_dir(root.as_ref()).join("sources")
}

/// a package to read from disk.
struct Wanted {
    id: String,
    name: String,
    package: PathBuf,
    /// where its source is laid out from, before anything it names outside it widens that: the
    /// workspace's root for a package inside it, its own directory otherwise. laid out from the
    /// workspace's root, a package holds only its own files at their places there, so a path a
    /// crate builds from `CARGO_MANIFEST_DIR`, such as a test's `../..`, lands where it does in the
    /// checkout rather than above the store path.
    base: PathBuf,
    /// the package's files, by their paths from the workspace's root.
    listed: Vec<String>,
    /// its targets' crate roots, by their paths from the workspace's root, where rustc starts
    /// reading its modules.
    roots: Vec<String>,
}

/// one file of a source as it's laid out.
#[derive(Debug)]
struct Placed {
    /// its path from the source's root.
    path: String,
    /// its path from the workspace's root, as the stat cache keys it.
    key: String,
    disk: PathBuf,
    entry: Entry,
}

/// a package's source, laid out.
#[derive(Debug)]
struct Laid {
    id: String,
    name: String,
    rel: String,
    files: Vec<Placed>,
}

impl Laid {
    /// what the source holds, which its NAR hash is a function of.
    fn manifest(&self) -> Sha256 {
        let mut text = String::new();
        for file in &self.files {
            text.push_str(&file.path);
            match &file.entry {
                Entry::File { digest, executable } => {
                    text.push_str(if *executable { "\0x\0" } else { "\0f\0" });
                    text.push_str(&digest.to_hex());
                }
                Entry::Symlink { target } => {
                    text.push_str("\0l\0");
                    text.push_str(target);
                }
            }
            text.push('\n');
        }
        Sha256::digest(text.as_bytes())
    }

    fn leaves(&self) -> impl Iterator<Item = (&str, Leaf<'_>)> {
        self.files.iter().map(|file| {
            let leaf = match &file.entry {
                Entry::File { digest, executable } => Leaf::File {
                    path: &file.disk,
                    executable: *executable,
                    digest: Some(*digest),
                },
                Entry::Symlink { target } => Leaf::Symlink {
                    target: target.as_bytes(),
                },
            };
            (file.path.as_str(), leaf)
        })
    }

    /// the source's NAR hash and size, streamed from disk.
    fn nar(&self) -> Result<Nar, RustError> {
        let mut hashing = Hashing::new(io::sink());
        dump_tree(self.leaves(), &mut hashing)
            .map_err(|error| RustError::Workspace(format!("{}'s source: {error}", self.name)))?;
        let (hash, size, _) = hashing.finish();
        Ok(Nar { hash, size })
    }
}

/// a NAR's hash and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Nar {
    hash: Sha256,
    size: u64,
}

/// every package a plan builds, scanned and addressed, which needs no store, so a build scans
/// while it connects.
#[derive(Debug)]
pub(crate) struct Sources {
    /// each registry crate's download, by package id.
    fetched: Vec<(String, shikumi_derivation::StoreDerivation)>,
    /// each source read from disk, with its NAR, the address its bytes give and its tree, if
    /// it's kept as one.
    addressed: Vec<(Arc<Laid>, Nar, SourceAddress, Option<Tree>)>,
}

/// what a build wants of its sources: the packages, by id, and whether each one read from disk
/// is kept as a tree, which only a build that may run in the owned sandbox reads.
#[derive(Debug)]
pub(crate) struct Wants<'a> {
    pub(crate) packages: BTreeSet<&'a str>,
    pub(crate) trees: bool,
}

/// where a scan's spans go, what released it, and the boot its caches vouch for.
pub(crate) struct Told<'a> {
    pub(crate) released: &'a [Release],
    pub(crate) trace: &'a Trace,
    pub(crate) boot: &'a Boot,
}

/// scans every package `wanted` names: its files hashed where their stat changed and its
/// source's address computed, and each registry crate's download written in memory. timed in
/// `trace` as the source scan, in two runs: the look at every file, released by `released`, and
/// the rest, whose span comes back with the sources.
pub(crate) async fn scan(
    dir: &StoreDir,
    toolchain: &Toolchain,
    metadata: &Metadata,
    wanted: &Wants<'_>,
    lock: &Lock,
    told: Told<'_>,
) -> Result<(Sources, Option<SpanId>), RustError> {
    let Told {
        released,
        trace,
        boot,
    } = told;
    let scan_from = trace.now();
    let mut fetched = Vec::new();
    let mut on_disk = Vec::new();
    for package in metadata
        .packages
        .iter()
        .filter(|package| wanted.packages.contains(package.id.as_str()))
    {
        match package.origin() {
            Origin::Registry => {
                let source = package.source.as_deref().unwrap_or_default();
                if source != CRATES_IO {
                    return Err(RustError::Workspace(format!(
                        "{} {} comes from the registry {source}, and only crates.io is supported",
                        package.name, package.version
                    )));
                }
                let key = Key {
                    name: package.name.clone(),
                    version: package.version.clone(),
                    source: package.source.clone(),
                };
                let checksum = lock.checksums.get(&key).ok_or_else(|| {
                    RustError::Lock(format!(
                        "{} {} has no checksum",
                        package.name, package.version
                    ))
                })?;
                let drv = download(dir, toolchain, &package.name, &package.version, checksum)?;
                fetched.push((package.id.clone(), drv));
            }
            Origin::Path | Origin::Git => on_disk.push(OnDisk {
                id: package.id.clone(),
                name: format!("{}-{}-source", package.name, package.version),
                package: package
                    .manifest_path
                    .parent()
                    .expect("a manifest is in a directory")
                    .to_owned(),
                roots: package
                    .targets
                    .iter()
                    .map(|target| target.src_path.clone())
                    .collect(),
            }),
        }
    }
    let root = metadata.workspace_root.clone();
    let caches = caches(&root);
    let kept_in = caches.clone();
    // the stat cache needs nothing Git lists, and what each package wants needs nothing the stat
    // cache holds, so each starts as soon as its own input is there.
    let loading = {
        let (caches, root, boot) = (caches.clone(), root.clone(), boot.clone());
        shikumi_parallel::run(move || {
            let _ = std::fs::create_dir_all(&caches);
            StatCache::<Scanner>::load_in(caches.join("stat.json"), &root.to_string_lossy(), &boot)
        })
    };
    let listings = Arc::new(listings(&root, &on_disk).await?);
    let wanting = {
        let (root, listings) = (root.clone(), listings.clone());
        shikumi_parallel::run(move || wanted_of(&root, on_disk, &listings))
    };
    let (packages, cache) = (wanting.await?, loading.await);
    let (laid, fresh, cache) = shikumi_parallel::run(move || {
        let tracked = &listings[&root].0;
        let (laid, fresh) = lay_out(&root, tracked, &cache, packages)?;
        Ok::<_, RustError>((laid, fresh, cache))
    })
    .await?;
    let seen = trace.record(Step::SourceScan, None, released, scan_from, trace.now());
    let rest_from = trace.now();
    let (laid, nars) = shikumi_parallel::run(move || {
        let kept: HashSet<&str> = laid
            .iter()
            .flat_map(|source| source.files.iter())
            .map(|file| file.key.as_str())
            .collect();
        cache.save(|file| kept.contains(file), fresh);
        let nars = hash_all(&caches.join("nars.json"), &laid)?;
        Ok::<_, RustError>((laid, nars))
    })
    .await?;
    let addressed: Vec<(Arc<Laid>, Nar, SourceAddress)> = laid
        .into_iter()
        .zip(nars)
        .map(|(laid, nar)| {
            let name =
                StoreName::new(laid.name.clone()).map_err(|e| RustError::Store(e.to_string()))?;
            let address = dir
                .source_address(&name, nar.hash, References::default())
                .map_err(|e| RustError::Store(e.to_string()))?;
            Ok((Arc::new(laid), nar, address))
        })
        .collect::<Result<_, RustError>>()?;
    let addressed = if wanted.trees {
        let workspace: Vec<String> = metadata
            .packages
            .iter()
            .map(|package| package.id.clone())
            .collect();
        let boot = boot.clone();
        shikumi_parallel::run(move || {
            let sources: Vec<(&Laid, &SourceAddress)> = addressed
                .iter()
                .map(|(laid, _, address)| (laid.as_ref(), address))
                .collect();
            let workspace: Vec<&str> = workspace.iter().map(String::as_str).collect();
            let made = trees::keep(&kept_in, &sources, &workspace, &boot)?;
            Ok::<_, RustError>(
                addressed
                    .into_iter()
                    .zip(made)
                    .map(|((laid, nar, address), tree)| (laid, nar, address, Some(tree)))
                    .collect(),
            )
        })
        .await?
    } else {
        addressed
            .into_iter()
            .map(|(laid, nar, address)| (laid, nar, address, None))
            .collect()
    };
    let scanned = trace.record(
        Step::SourceScan,
        None,
        &[Release::after(seen)],
        rest_from,
        trace.now(),
    );
    Ok((Sources { fetched, addressed }, scanned))
}

impl Sources {
    /// each package's source, by id, at the store path it has or is about to have, which a plan
    /// is made from before the store is reached.
    pub(crate) fn sources(&self) -> HashMap<String, Source> {
        let mut sources = HashMap::new();
        for (laid, _, address, _) in &self.addressed {
            let files: Files = laid
                .files
                .iter()
                .map(|file| (file.path.clone(), file.entry.clone()))
                .collect();
            sources.insert(
                laid.id.clone(),
                Source::Store {
                    path: address.path().clone(),
                    rel: laid.rel.clone(),
                    files: Arc::new(files),
                },
            );
        }
        for (id, drv) in &self.fetched {
            sources.insert(
                id.clone(),
                Source::Crate {
                    file: output(drv).clone(),
                },
            );
        }
        sources
    }

    /// what the engine puts in the store when it needs to: each source read from disk, and each
    /// registry crate's download. a source kept as a tree is streamed from it, since its files
    /// were held to the digests its address was computed from as they were copied there, and
    /// it's what the owned sandbox shows in its place; any other is streamed from the checkout,
    /// and the store refuses it if a file changed since it was addressed.
    pub(crate) fn inputs(&self) -> Vec<Input> {
        let added = self.addressed.iter().map(|(laid, nar, address, tree)| {
            let produce: Arc<dyn Fn() -> shikumi_transport::NarReader + Send + Sync> = match tree {
                Some(tree) => {
                    let tree = tree.clone();
                    Arc::new(move || {
                        let tree = tree.clone();
                        shikumi_transport::produced(move |mut out| {
                            shikumi_derivation::dump_into(tree.path(), &mut out)
                        })
                    })
                }
                None => {
                    let laid = laid.clone();
                    Arc::new(move || {
                        let laid = laid.clone();
                        shikumi_transport::produced(move |mut out| {
                            dump_tree(laid.leaves(), &mut out)
                        })
                    })
                }
            };
            Input::Added {
                address: address.clone(),
                nar_size: nar.size,
                nar: produce,
                tree: tree.clone(),
            }
        });
        let fetched = self
            .fetched
            .iter()
            .map(|(_, drv)| Input::Fetched(Box::new(drv.clone())));
        added.chain(fetched).collect()
    }
}

/// whether `bytes`, a path's after its leading slash, hold no empty, `.` or `..` component: a path
/// [`normalize`] would give back unchanged.
fn clean(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes
            .split(|&byte| byte == b'/')
            .all(|part| !part.is_empty() && part != b"." && part != b"..")
}

/// [`relative`] as a string. a large workspace asks it for every file it has, nearly all of them
/// clean and under `base` as written, so those take their bytes after `base`'s instead of walking
/// both paths' components.
fn relative_text(base: &Path, path: &Path) -> String {
    let (base_bytes, path_bytes) = (
        base.as_os_str().as_encoded_bytes(),
        path.as_os_str().as_encoded_bytes(),
    );
    if base_bytes.len() > 1
        && base_bytes[0] == b'/'
        && path_bytes.len() > base_bytes.len() + 1
        && path_bytes.starts_with(base_bytes)
        && path_bytes[base_bytes.len()] == b'/'
        && clean(&base_bytes[1..])
        && clean(&path_bytes[base_bytes.len() + 1..])
        && let Ok(rest) = std::str::from_utf8(&path_bytes[base_bytes.len() + 1..])
    {
        return rest.to_owned();
    }
    relative(base, path).to_string_lossy().into_owned()
}

/// [`normalize`], giving back a path that's already what it gives as it is.
fn normalized(path: PathBuf) -> PathBuf {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.len() > 1 && bytes[0] == b'/' && clean(&bytes[1..]) {
        return path;
    }
    normalize(&path)
}

/// a package read from disk, by its id, the name its source's store path takes, its directory and
/// its targets' crate roots.
struct OnDisk {
    id: String,
    name: String,
    package: PathBuf,
    roots: Vec<PathBuf>,
}

/// a directory's files, relative to it and sorted: what Git tracks there, or, where Git doesn't
/// know the directory, every file under it.
#[derive(Debug)]
struct Listing(Vec<String>);

/// the workspace's root and each package outside it, each with its listing.
type Listings = HashMap<PathBuf, Listing>;

/// lists the workspace's root and each package outside it, side by side.
async fn listings(root: &Path, on_disk: &[OnDisk]) -> Result<Listings, RustError> {
    let mut directories: BTreeSet<PathBuf> = BTreeSet::from([root.to_owned()]);
    directories.extend(
        on_disk
            .iter()
            .map(|package| &package.package)
            .filter(|package| !package.starts_with(root))
            .cloned(),
    );
    let mut listing = tokio::task::JoinSet::new();
    for directory in directories {
        listing.spawn(async move {
            let tracked = tracked(&directory).await;
            (directory, tracked)
        });
    }
    let mut listings = HashMap::new();
    while let Some(listed) = listing.join_next().await {
        let (directory, tracked) = listed.expect("listing a directory doesn't panic");
        let files = match tracked? {
            Some(files) => files,
            None => {
                let directory = directory.clone();
                shikumi_parallel::blocking(move || walk(&directory)).await?
            }
        };
        listings.insert(directory, Listing(files));
    }
    Ok(listings)
}

/// what Git says when a directory isn't in a repository, the one failure that means "list it
/// whole" rather than an error: Git's own wording, with its messages kept in English.
const NOT_A_REPOSITORY: &str = "not a git repository";

/// every file Git tracks under `directory`, submodules' included, relative to it and sorted;
/// none when `directory` isn't in a Git repository or Git tracks nothing in it. any other failure of Git's, such as a
/// repository it won't read for its owner or a corrupt index, is an error naming what Git said,
/// since listing the directory instead would take files Git doesn't track.
async fn tracked(directory: &Path) -> Result<Option<Vec<String>>, RustError> {
    let mut listing = shikumi_descriptors::command("git");
    listing
        .arg("-C")
        .arg(directory)
        .args(["ls-files", "-z", "--cached", "--recurse-submodules"])
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null());
    let output = shikumi_parallel::process::output(listing).await;
    let failed = |detail: String| RustError::Tool {
        tool: "git ls-files".to_owned(),
        detail: format!("in {}: {detail}", directory.display()),
    };
    match output {
        // a package none of whose files Git tracks is one Git doesn't know, whether its repository
        // ignores it or it isn't added yet, so it's listed whole. `--cached` reads only the
        // index, never an exclude file, so the answer is the repository's alone.
        Ok(output) if output.status.success() => {
            let listed = from_listing(&output.stdout).map_err(failed)?;
            Ok((!listed.is_empty()).then_some(listed))
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains(NOT_A_REPOSITORY) {
                Ok(None)
            } else {
                Err(failed(stderr.trim().to_owned()))
            }
        }
        Err(error) if directory.ancestors().any(|dir| dir.join(".git").exists()) => Err(failed(
            format!("{error}, and a package in a Git repository is what Git tracks"),
        )),
        Err(_) => Ok(None),
    }
}

/// reads `git ls-files -z` output, sorted. a tracked file whose name isn't UTF-8 is an error, not
/// a skip: a source left without a file it holds on disk would fail its compile for a reason no
/// message names.
fn from_listing(listing: &[u8]) -> Result<Vec<String>, String> {
    let mut files = listing
        .split(|&b| b == 0)
        .filter(|file| !file.is_empty())
        .map(|file| {
            std::str::from_utf8(file).map(str::to_owned).map_err(|_| {
                format!(
                    "Git tracks {}, whose name isn't UTF-8, which no source can hold",
                    String::from_utf8_lossy(file)
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    files.sort_unstable();
    Ok(files)
}

/// every file under `directory`, relative to it and sorted, for a directory Git doesn't know. a
/// hidden directory or one named `target` is never a source's, so neither is walked.
fn walk(directory: &Path) -> Result<Vec<String>, RustError> {
    fn walk_into(base: &Path, dir: &Path, files: &mut Vec<String>) -> Result<(), RustError> {
        for entry in std::fs::read_dir(dir).map_err(RustError::io(dir))? {
            let entry = entry.map_err(RustError::io(dir))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(RustError::io(&path))?;
            let name = entry.file_name();
            if kind.is_dir() {
                if name.to_string_lossy().starts_with('.') || name == "target" {
                    continue;
                }
                walk_into(base, &path, files)?;
            } else {
                files.push(relative(base, &path).to_string_lossy().into_owned());
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk_into(directory, directory, &mut files)?;
    files.sort_unstable();
    Ok(files)
}

/// each package's own files from the listing its directory is in, by their paths from the
/// workspace's root. a listing is sorted, so a package's files are one range of it, found by a
/// binary search: the whole is linear in the listings and the packages.
fn wanted_of(
    root: &Path,
    on_disk: Vec<OnDisk>,
    listings: &Listings,
) -> Result<Vec<Wanted>, RustError> {
    on_disk
        .into_par_iter()
        .map(
            |OnDisk {
                 id,
                 name,
                 package,
                 roots,
             }| {
                let (from, base) = if package.starts_with(root) {
                    (root, root.to_owned())
                } else {
                    (package.as_path(), package.clone())
                };
                let listing = listings
                    .get(from)
                    .expect("every package's directory or the workspace's root was listed");
                let inside = relative_text(from, &package);
                let mut listed: Vec<String> = owned(&listing.0, &inside)
                    .map(|file| relative_text(root, &package.join(file)))
                    .collect();
                // a package the listing holds none of is one Git doesn't know, such as a member
                // in a directory its repository ignores, so it's listed whole, as the listing of a
                // directory Git doesn't know is. a package with some files tracked keeps what Git
                // tracks, as Cargo packages it.
                if listed.is_empty() {
                    let walked = walk(&package)?;
                    listed = owned(&walked, "")
                        .map(|file| relative_text(root, &package.join(file)))
                        .collect();
                }
                let roots = roots.iter().map(|path| relative_text(root, path)).collect();
                Ok(Wanted {
                    id,
                    name,
                    package,
                    base,
                    listed,
                    roots,
                })
            },
        )
        .collect()
}

/// the files of `listing` that belong to the package at `inside`, a directory relative to the
/// listing's: those under it, less what Cargo leaves out of a package (Cargo 1.99.0 and 1.100.0
/// `list_files`, `src/sources/path.rs`), its top-level `target` and every directory under it
/// holding a `Cargo.toml` of its own, a package nested inside it; and less hidden entries, which
/// Cargo keeps when Git tracks them, since they hold tools' state rather than what a compile reads.
fn owned<'a>(listing: &'a [String], inside: &str) -> impl Iterator<Item = &'a str> {
    let prefix = if inside.is_empty() {
        String::new()
    } else {
        format!("{inside}/")
    };
    let start = listing.partition_point(|file| file.as_str() < prefix.as_str());
    let files: Vec<&str> = listing[start..]
        .iter()
        .map(String::as_str)
        .take_while(|file| file.starts_with(&prefix))
        .map(|file| &file[prefix.len()..])
        .collect();
    let nested: HashSet<&str> = files
        .iter()
        .filter_map(|file| file.strip_suffix("/Cargo.toml"))
        .collect();
    files.into_iter().filter(move |file| {
        !(file.starts_with("target/")
            || file.split('/').any(|part| part.starts_with('.'))
            || file
                .match_indices('/')
                .any(|(at, _)| nested.contains(&file[..at])))
    })
}

/// what a file is, as a source holds it, from how the stat cache saw it.
fn entry(seen: &Seen<crate::scan::Named>) -> Option<Entry> {
    match seen {
        Seen::File {
            digest, executable, ..
        } => Some(Entry::File {
            digest: *digest,
            executable: *executable,
        }),
        Seen::Symlink { target } => Some(Entry::Symlink {
            target: target.clone(),
        }),
        Seen::Absent => None,
    }
}

/// how rustc reads a file it reached, which says where the modules it declares are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Reading {
    /// a crate root, a `mod.rs` or a `#[path]` file: its modules are beside it.
    Owns,
    /// any other `foo.rs` a module declaration reached: its modules are under `foo/`.
    Under,
    /// a file only an include reached. the modules it declares are resolved from the file that
    /// includes it, which its own reading can't say, so they're followed only once Git tracks
    /// them.
    Included,
}

/// each package's source: its listed files and, round by round, every existing file rustc can
/// reach from the package's crate roots: the modules each reached file declares, read the way
/// rustc reached it, and the files each includes, all seen through the stat cache, which hashes
/// and scans only files whose stat changed. a file rustc can't reach, a scratch `src/tls.rs`
/// beside the `src/net/tls.rs` that `src/net.rs` declares, say, stays out unless Git tracks it.
/// a tracked symlink whose target is a path Git tracks inside the workspace, `tracked` the
/// workspace root's listing, brings what Git tracks under that path, as [`link_through`] places
/// it; any other symlink is held as itself, so a link to a file outside the workspace, a secret
/// say, never brings the file with it. returns what the cache should keep fresh.
fn lay_out(
    root: &Path,
    tracked: &[String],
    cache: &StatCache<Scanner>,
    wanted: Vec<Wanted>,
) -> Result<(Vec<Laid>, Fresh<crate::scan::Named>), RustError> {
    let mut seen: HashMap<String, Seen<crate::scan::Named>> = HashMap::new();
    let mut fresh = Fresh::default();
    let mut see = |keys: Vec<String>, seen: &mut HashMap<String, Seen<crate::scan::Named>>| {
        let keys: Vec<String> = keys
            .into_iter()
            .filter(|key| !seen.contains_key(key))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let (views, more) = cache
            .see(root, &keys, Scanner::for_file)
            .map_err(RustError::io(root))?;
        fresh.extend(more);
        seen.extend(keys.into_iter().zip(views));
        Ok::<_, RustError>(())
    };
    see(
        wanted
            .iter()
            .flat_map(|w| w.listed.iter().chain(&w.roots).cloned())
            .collect(),
        &mut seen,
    )?;
    // a crate root Git doesn't track yet, a new binary's say, is read like any file it reaches.
    let mut members: Vec<BTreeSet<String>> = wanted
        .par_iter()
        .map(|w| {
            w.listed
                .iter()
                .chain(&w.roots)
                .filter(|key| entry(&seen[*key]).is_some())
                .cloned()
                .collect()
        })
        .collect();
    let mut frontier: Vec<Vec<(String, Reading)>> = wanted
        .par_iter()
        .map(|w| {
            w.roots
                .iter()
                .filter(|key| entry(&seen[*key]).is_some())
                .map(|key| (key.clone(), Reading::Owns))
                .collect()
        })
        .collect();
    let mut followed: Vec<HashSet<(String, Reading)>> = frontier
        .par_iter()
        .map(|reached| reached.iter().cloned().collect())
        .collect();
    let mut included: Vec<HashSet<String>> = vec![HashSet::new(); wanted.len()];
    while frontier.iter().any(|reached| !reached.is_empty()) {
        let named: Vec<Vec<(String, Reading)>> = wanted
            .par_iter()
            .zip(&frontier)
            .map(|(w, reached)| {
                reached
                    .iter()
                    .flat_map(|(key, reading)| names(root, &w.package, key, &seen[key], *reading))
                    .collect()
            })
            .collect();
        see(
            named.iter().flatten().map(|(key, _)| key.clone()).collect(),
            &mut seen,
        )?;
        let seen = &seen;
        members
            .par_iter_mut()
            .zip(&mut frontier)
            .zip(&mut followed)
            .zip(&mut included)
            .zip(named)
            .for_each(|((((member, next), followed), included), named)| {
                next.clear();
                for (key, reading) in named {
                    // an include is read whether or not it's there, as a module's candidates
                    // aren't: one behind a symlink is seen as absent, and refused by its link.
                    if reading == Reading::Included {
                        included.insert(key.clone());
                    }
                    if entry(&seen[&key]).is_none() {
                        continue;
                    }
                    member.insert(key.clone());
                    if followed.insert((key.clone(), reading)) {
                        next.push((key, reading));
                    }
                }
            });
    }
    let named: Vec<BTreeSet<String>> = followed
        .into_iter()
        .zip(included)
        .map(|(followed, included)| {
            let mut named: BTreeSet<String> = included.into_iter().collect();
            named.extend(followed.into_iter().map(|(key, _)| key));
            named
        })
        .collect();
    let placed = link_through(root, tracked, members, &named, &mut seen, &mut see)?;
    let laid = wanted
        .into_par_iter()
        .zip(placed)
        .map(|(w, placed)| {
            // each file's place in the source, and the file on disk it's read from, which a link
            // brought from elsewhere in the workspace.
            let disk: Vec<(String, PathBuf, PathBuf, Entry)> = placed
                .into_iter()
                .filter_map(|(place, key)| {
                    let entry = entry(&seen[&key])?;
                    let (at, disk) = (normalized(root.join(&place)), normalized(root.join(&key)));
                    Some((key, at, disk, entry))
                })
                .collect();
            let mut base = w.base.clone();
            for path in disk.iter().map(|(_, at, _, _)| at).chain([&w.package]) {
                while !path.starts_with(&base) {
                    base = base
                        .parent()
                        .ok_or_else(|| {
                            RustError::Workspace(format!(
                                "{} shares no directory with its package",
                                path.display()
                            ))
                        })?
                        .to_owned();
                }
            }
            let mut files: Vec<Placed> = disk
                .into_iter()
                .map(|(key, at, disk, entry)| Placed {
                    path: at
                        .strip_prefix(&base)
                        .expect("every file is under the root")
                        .to_string_lossy()
                        .into_owned(),
                    key,
                    disk,
                    entry,
                })
                .collect();
            files.sort_by(|a, b| a.path.cmp(&b.path));
            let rel = w
                .package
                .strip_prefix(&base)
                .expect("the package is under the root")
                .to_string_lossy()
                .into_owned();
            Ok(Laid {
                id: w.id,
                name: w.name,
                rel,
                files,
            })
        })
        .collect::<Result<Vec<_>, RustError>>()?;
    Ok((laid, fresh))
}

/// each package's `members` by their places in its source, each with the file it's read from, by
/// their paths from the workspace's root. a member is at its own place, but a tracked symlink
/// whose target resolves inside the workspace to a path in its listing, `tracked`, is replaced by
/// every file listed under that path, less hidden ones, at the link's place, as a checkout shows
/// them through the link; a file it brings that's a link too is followed the same way.
///
/// a link to a path outside the workspace, or to one the listing doesn't hold, is held as itself.
/// it's refused, naming it, when one of `named`, the paths rustc reads, is the link or a file under
/// it, since the source can't hold what it points at. a link whose target holds the link, or
/// that's reached again through the links it led to, is a cycle, refused naming the links.
fn link_through(
    root: &Path,
    tracked: &[String],
    members: Vec<BTreeSet<String>>,
    named: &[BTreeSet<String>],
    seen: &mut HashMap<String, Seen<crate::scan::Named>>,
    see: &mut impl FnMut(
        Vec<String>,
        &mut HashMap<String, Seen<crate::scan::Named>>,
    ) -> Result<(), RustError>,
) -> Result<Vec<BTreeMap<String, String>>, RustError> {
    // each place's file, with the links that led to it.
    let mut placed: Vec<BTreeMap<String, (String, Vec<String>)>> = members
        .into_iter()
        .map(|member| {
            member
                .into_iter()
                .map(|key| (key.clone(), (key, Vec::new())))
                .collect()
        })
        .collect();
    // each package's links held as themselves, by place, with why.
    let mut held: Vec<HashMap<String, String>> = vec![HashMap::new(); placed.len()];
    loop {
        let mut brought = Vec::new();
        for (package, held) in placed.iter_mut().zip(&mut held) {
            let links: Vec<(String, String, Vec<String>, String)> = package
                .iter()
                .filter(|(place, _)| !held.contains_key(*place))
                .filter_map(|(place, (key, chain))| match seen.get(key) {
                    Some(Seen::Symlink { target }) => {
                        Some((place.clone(), key.clone(), chain.clone(), target.clone()))
                    }
                    _ => None,
                })
                .collect();
            for (place, key, chain, target) in links {
                let Some(into) = resolved(root, &key, &target) else {
                    held.insert(place, format!("points at {target}, outside the workspace"));
                    continue;
                };
                let under = tracked_under(tracked, &into);
                if under.is_empty() {
                    held.insert(
                        place,
                        format!("points at {target}, which the workspace's files don't hold"),
                    );
                    continue;
                }
                let holds = into.is_empty() || key == into || key.starts_with(&format!("{into}/"));
                if holds || chain.contains(&key) {
                    let mut links = chain;
                    links.push(key);
                    return Err(RustError::Workspace(format!(
                        "the symlinks {} lead back into themselves, so no source can hold them",
                        links.join(" -> ")
                    )));
                }
                package.remove(&place);
                let mut chain = chain;
                chain.push(key);
                for file in under {
                    brought.push(file.to_owned());
                    let at = format!("{place}{}", &file[into.len()..]);
                    package.insert(at, (file.to_owned(), chain.clone()));
                }
            }
        }
        if brought.is_empty() {
            break;
        }
        see(brought, seen)?;
    }
    for (held, named) in held.iter().zip(named) {
        for key in named {
            let through = std::iter::successors(Some(key.as_str()), |path| {
                path.rsplit_once('/').map(|(parent, _)| parent)
            })
            .find_map(|path| held.get(path).map(|why| (path, why)));
            if let Some((link, why)) = through {
                return Err(RustError::Workspace(format!(
                    "{key} is read through the symlink {link}, which {why}, so its source can't \
                     hold what it reads"
                )));
            }
        }
    }
    Ok(placed
        .into_iter()
        .map(|package| {
            package
                .into_iter()
                .map(|(place, (key, _))| (place, key))
                .collect()
        })
        .collect())
}

/// where the symlink at `key` points, `target` read from beside it, as a path from the
/// workspace's root `root`: none for one that leads outside it. the empty path is the root.
fn resolved(root: &Path, key: &str, target: &str) -> Option<String> {
    let beside = root.join(key);
    let beside = beside.parent().expect("a link is in a directory");
    let at = normalized(beside.join(target));
    let inside = at.strip_prefix(root).ok()?;
    Some(inside.to_string_lossy().into_owned())
}

/// what `tracked`, sorted, holds at `path` or under it, hidden entries left out as a package's
/// own are: the file itself, or a directory's files.
fn tracked_under<'a>(tracked: &'a [String], path: &str) -> Vec<&'a str> {
    if let Ok(at) = tracked.binary_search_by(|file| file.as_str().cmp(path)) {
        return vec![tracked[at].as_str()];
    }
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    };
    // a directory's files are the one range that starts with `prefix`, not with `path`: `docs-x`
    // sorts between `docs` and `docs/a`.
    let start = tracked.partition_point(|file| file.as_str() < prefix.as_str());
    tracked[start..]
        .iter()
        .map(String::as_str)
        .take_while(|file| file.starts_with(&prefix))
        .filter(|file| {
            file[prefix.len()..]
                .split('/')
                .all(|part| !part.starts_with('.'))
        })
        .collect()
}

/// what the file at `key`, read as `reading`, names, by their paths from the workspace's root,
/// each with how rustc reads it: none for anything but a Rust source.
fn names(
    root: &Path,
    package: &Path,
    key: &str,
    seen: &Seen<crate::scan::Named>,
    reading: Reading,
) -> Vec<(String, Reading)> {
    let Seen::File { derived, .. } = seen else {
        return Vec::new();
    };
    let path = root.join(key);
    let directory = path.parent().expect("a file is in a directory");
    let stem = path.file_stem().unwrap_or_default();
    derived
        .0
        .iter()
        .filter_map(|name| {
            let (named, reached) = match name {
                Name::Beside(name) => (directory.join(name), Reading::Included),
                Name::Manifest(name) => (package.join(name), Reading::Included),
                Name::Module {
                    stem: behind,
                    path,
                    owns,
                } => {
                    let base = match reading {
                        Reading::Included => return None,
                        Reading::Under if *behind => directory.join(stem),
                        Reading::Owns | Reading::Under => directory.to_owned(),
                    };
                    let reached = if *owns { Reading::Owns } else { Reading::Under };
                    (base.join(path), reached)
                }
            };
            Some((relative_text(root, &named), reached))
        })
        .collect()
}

/// each source's NAR hash and size: from the workspace's cache of them by what each source holds,
/// or streamed from disk, side by side, for a source that changed. the cache keeps only the
/// sources this plan has, and is written into place as the stat cache is.
fn hash_all(path: &Path, laid: &[Laid]) -> Result<Vec<Nar>, RustError> {
    shikumi_stat::sweep(path);
    let cached: HashMap<Sha256, Nar> = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<(Sha256, Nar)>>(&bytes).ok())
        .map(|entries| entries.into_iter().collect())
        .unwrap_or_default();
    let manifests: Vec<Sha256> = laid.iter().map(Laid::manifest).collect();
    let nars: Vec<Nar> = laid
        .par_iter()
        .zip(&manifests)
        .map(|(laid, manifest)| match cached.get(manifest) {
            Some(nar) => Ok(*nar),
            None => laid.nar(),
        })
        .collect::<Result<_, _>>()?;
    let kept: BTreeMap<&Sha256, &Nar> = manifests.iter().zip(&nars).collect();
    if kept.len() != cached.len() || kept.keys().any(|manifest| !cached.contains_key(*manifest)) {
        let bytes = serde_json::to_vec(&kept.into_iter().collect::<Vec<_>>())
            .expect("NAR hashes serialize");
        let _ = shikumi_stat::replace(path, &bytes);
    }
    Ok(nars)
}

fn output(drv: &shikumi_derivation::StoreDerivation) -> &StorePath {
    drv.output(shikumi_action::OUTPUT)
        .expect("a download has its one output")
}

/// the fixed-output derivation that downloads a crates.io crate, checked against its checksum.
fn download(
    dir: &StoreDir,
    toolchain: &Toolchain,
    name: &str,
    version: &str,
    checksum: &str,
) -> Result<shikumi_derivation::StoreDerivation, RustError> {
    let sha256 = Sha256::parse_hex(checksum)
        .map_err(|e| RustError::Lock(format!("{name} {version}'s checksum: {e}")))?;
    let store_name = StoreName::new(format!("{name}-{version}.crate"))
        .map_err(|e| RustError::Store(e.to_string()))?;
    let mut drv = Derivation::new(
        store_name,
        Outputs::Fixed(FixedHash {
            ingestion: Ingestion::Flat,
            sha256,
        }),
        toolchain.system.clone(),
        format!("{}/bin/curl", dir.display(&toolchain.curl)),
    );
    let placeholder = shikumi_action::output().placeholder();
    for arg in [
        "--fail",
        "--location",
        "--silent",
        "--show-error",
        "--retry",
        "3",
        "--cacert",
        &format!(
            "{}/etc/ssl/certs/ca-bundle.crt",
            dir.display(&toolchain.cacert)
        ),
        "--output",
        &placeholder,
        // crates.io's download URL (`dl` in its index's config.json, with Cargo 1.99.0's and
        // 1.100.0's `crate_url` appending the crate and version,
        // `crates/cargo-util/src/registry.rs`).
        &format!("https://static.crates.io/crates/{name}/{version}/download"),
    ] {
        drv.arg(arg);
    }
    drv.input_source(toolchain.curl.clone());
    drv.input_source(toolchain.cacert.clone());
    dir.synthesize(drv)
        .map_err(|e| RustError::Store(format!("{name} {version}'s download: {e}")))
}

/// the NAR bytes planning sends to add a workspace package's source the store doesn't have: its
/// files, laid out under the workspace's root as planning lays them out, with nothing cached.
pub fn source_bytes(package: &Path, workspace_root: &Path) -> Result<u64, RustError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .map_err(|error| RustError::Start(error.to_string()))?;
    let on_disk = vec![OnDisk {
        id: String::new(),
        name: "source".to_owned(),
        package: package.to_owned(),
        roots: default_roots(package),
    }];
    let listings = runtime.block_on(listings(workspace_root, &on_disk))?;
    let wanted = wanted_of(workspace_root, on_disk, &listings)?;
    // a cache that was never written: everything is hashed, and nothing is kept.
    let cache = StatCache::<Scanner>::load_in(
        nowhere(workspace_root),
        &workspace_root.to_string_lossy(),
        &Boot::unknown(),
    );
    let tracked = &listings[workspace_root].0;
    let (laid, _) = lay_out(workspace_root, tracked, &cache, wanted)?;
    Ok(laid[0].nar()?.size)
}

/// the crate roots a package has in Cargo's documented default layout, where they exist: its
/// library, its binary, its build script and each file of its `src/bin`, `tests`, `examples` and
/// `benches`. it's for a package read without Cargo's metadata, which would name them.
fn default_roots(package: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = ["src/lib.rs", "src/main.rs", "build.rs"]
        .iter()
        .map(|file| package.join(file))
        .collect();
    for directory in ["src/bin", "tests", "examples", "benches"] {
        if let Ok(entries) = std::fs::read_dir(package.join(directory)) {
            roots.extend(entries.filter_map(Result::ok).map(|entry| entry.path()));
        }
    }
    roots.retain(|path| path.extension().is_some_and(|ext| ext == "rs") && path.is_file());
    roots.sort();
    roots
}

/// a path no stat cache is at, so loading one there starts empty; loading marks it used beside
/// it, which goes nowhere for a directory that doesn't exist.
fn nowhere(root: &Path) -> PathBuf {
    caches(root).join("none").join("stat.json")
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use shikumi_testing::peak_rss;

    use super::*;

    /// the boot a test's caches beside `root` vouch for, named by a file among them, so no test
    /// reads the machine's.
    fn boot_of(root: &Path) -> Boot {
        let caches = caches(root);
        std::fs::create_dir_all(&caches).unwrap();
        let named = caches.join("boot_id");
        std::fs::write(&named, "this boot").unwrap();
        Boot::at(&named)
    }

    // the fast paths give exactly what the walks they skip give, on paths that take them and on
    // every kind of path that doesn't.
    #[test]
    fn a_relative_or_normalized_path_is_what_the_walk_gives() {
        let paths = [
            "/w/crates/a/src/lib.rs",
            "/w/crates/a",
            "/w",
            "/w/",
            "/w//x",
            "/w/./x",
            "/w/a/../b",
            "/wx/a",
            "/elsewhere/a",
            "/w/a/.",
            "/w/a/..",
        ];
        for base in ["/w", "/w/crates", "/w/", "/w/./crates", "/"] {
            for path in paths {
                let (base, path) = (Path::new(base), Path::new(path));
                assert_eq!(
                    relative_text(base, path),
                    relative(base, path).to_string_lossy(),
                    "{path:?} from {base:?}"
                );
            }
        }
        for path in paths {
            assert_eq!(
                normalized(PathBuf::from(path)),
                normalize(Path::new(path)),
                "{path:?}"
            );
        }
    }

    fn write(root: &Path, files: &[(&str, &str)]) {
        for (path, contents) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
    }

    fn git(root: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "git {args:?} failed in {}",
            root.display()
        );
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap()
    }

    /// the package at `package` laid out as planning lays it out, with the workspace's stat cache,
    /// and how many files it hashed afresh.
    fn try_lay(root: &Path, package: &Path) -> Result<(Laid, usize), RustError> {
        let on_disk = vec![OnDisk {
            id: String::new(),
            name: "p-0.1.0-source".to_owned(),
            package: package.to_owned(),
            roots: default_roots(package),
        }];
        let listings = runtime().block_on(listings(root, &on_disk))?;
        let wanted = wanted_of(root, on_disk, &listings)?;
        let cache = StatCache::<Scanner>::load_in(
            caches(root).join("stat.json"),
            &root.to_string_lossy(),
            &boot_of(root),
        );
        let (mut laid, fresh) = lay_out(root, &listings[root].0, &cache, wanted)?;
        let hashed = fresh.len();
        cache.save(|_| true, fresh);
        Ok((laid.remove(0), hashed))
    }

    fn lay(root: &Path, package: &Path) -> (Laid, usize) {
        try_lay(root, package).unwrap()
    }

    fn paths(laid: &Laid) -> Vec<&str> {
        laid.files.iter().map(|file| file.path.as_str()).collect()
    }

    // a file Git doesn't track and no source names, such as an editor's backup or a credential,
    // never enters the source, so its address is what it would be without them; a file Git
    // doesn't track that a source does name, a new module or an included file, is in it, so the
    // compile that reads it finds it, as under Cargo.
    #[test]
    fn untracked_files_enter_the_source_only_when_a_source_names_them() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(
            root,
            &[
                ("Cargo.toml", "[workspace]\nmembers = [\"a\"]\n"),
                ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
                ("a/src/lib.rs", "pub fn f() {}\n"),
                ("a/README.md", "# a\n"),
            ],
        );
        git(root, &["init", "-q"]);
        git(root, &["add", "."]);
        let package = root.join("a");
        let (before, _) = lay(root, &package);
        write(
            root,
            &[
                ("a/src/lib.rs~", "pub fn f() {}\n"),
                ("a/credentials.json", "{\"key\": \"secret\"}\n"),
                ("a/core", "\0\0dumped\0"),
            ],
        );
        let (with_untracked, _) = lay(root, &package);
        assert_eq!(paths(&with_untracked), paths(&before));
        assert_eq!(
            with_untracked.nar().unwrap(),
            before.nar().unwrap(),
            "a file nothing reads changed the source's address"
        );
        write(
            root,
            &[
                (
                    "a/src/lib.rs",
                    "mod new;\npub const D: &str = include_str!(\"../data/d.txt\");\n",
                ),
                ("a/src/new.rs", "pub fn g() {}\n"),
                ("a/data/d.txt", "d"),
            ],
        );
        let (named, _) = lay(root, &package);
        assert_eq!(
            paths(&named),
            [
                "Cargo.toml",
                "README.md",
                "data/d.txt",
                "src/lib.rs",
                "src/new.rs",
            ]
            .map(|path| format!("a/{path}"))
        );
        assert_eq!(named.rel, "a");
    }

    // a module is in the source where rustc would look for it from the file that declares it,
    // read the way rustc reached that file: `src/net.rs` is a `foo.rs`, so its `mod tls;` is
    // `src/net/tls.rs`, and a scratch `src/tls.rs` beside it stays out; an integration test is a
    // crate root, so its `mod common;` is `tests/common.rs`, never `tests/it/common.rs`.
    #[test]
    fn a_module_is_in_the_source_only_where_rustc_would_look_for_it() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(
            root,
            &[
                ("a/Cargo.toml", "[package]\n"),
                ("a/src/lib.rs", "mod net;\n"),
                ("a/src/net.rs", "mod tls;\n"),
                ("a/src/net/tls.rs", "pub fn t() {}\n"),
                ("a/tests/it.rs", "mod common;\n"),
            ],
        );
        git(root, &["init", "-q"]);
        git(root, &["add", "."]);
        write(
            root,
            &[
                ("a/src/tls.rs", "// scratch\n"),
                ("a/tests/common.rs", "pub fn c() {}\n"),
                ("a/tests/it/common.rs", "// scratch\n"),
                ("a/src/net/new.rs", "pub fn n() {}\n"),
            ],
        );
        write(root, &[("a/src/net.rs", "mod tls;\nmod new;\n")]);
        let (laid, _) = lay(root, &root.join("a"));
        assert_eq!(
            paths(&laid),
            [
                "Cargo.toml",
                "src/lib.rs",
                "src/net.rs",
                "src/net/new.rs",
                "src/net/tls.rs",
                "tests/common.rs",
                "tests/it.rs",
            ]
            .map(|path| format!("a/{path}"))
        );
    }

    // a tracked symlink out of the workspace is held as itself and never brings what it points
    // at: a link to a secret outside the package doesn't put the secret in the store, nor widen
    // the source to hold it. a file Git tracks under a directory since replaced by a symlink,
    // itself a symlink out of the workspace here, is no file of the package's at all.
    #[test]
    fn a_tracked_symlink_out_of_the_workspace_never_brings_its_target_into_the_source() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(outside.path().join("secret"), "not for the store").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", outside.path().join("inner")).unwrap();
        write(
            root,
            &[
                ("a/Cargo.toml", "[package]\n"),
                ("a/src/lib.rs", "pub fn f() {}\n"),
                ("a/sub/inner", "tracked here"),
            ],
        );
        std::os::unix::fs::symlink(outside.path().join("secret"), root.join("a/config")).unwrap();
        git(root, &["init", "-q"]);
        git(root, &["add", "."]);
        shikumi_tree::remove_tree(&root.join("a/sub")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("a/sub")).unwrap();
        let (laid, _) = lay(root, &root.join("a"));
        assert_eq!(laid.rel, "a", "a symlink's target widened the source");
        assert_eq!(paths(&laid), ["a/Cargo.toml", "a/config", "a/src/lib.rs"]);
        assert!(matches!(laid.files[1].entry, Entry::Symlink { .. }));
    }

    // a tracked link to a directory Git tracks elsewhere in the workspace brings that directory's
    // tracked files, hidden ones aside, at the link's place, as jj v0.47.1's cli/docs does for its
    // workspace's docs/: a build script that checks what the link reaches, and an include whose
    // path it then sets, find the files where a checkout has them. a link to a directory Git
    // doesn't track is held as itself.
    #[test]
    fn a_tracked_link_into_the_workspace_brings_what_git_tracks_there() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(
            root,
            &[
                ("a/Cargo.toml", "[package]\n"),
                (
                    "a/src/lib.rs",
                    "pub const G: &str = include_str!(concat!(\"../\", env!(\"D\"), \"guide.md\"));\n",
                ),
                ("docs/guide.md", "# guide\n"),
                ("docs/index.md", "# index\n"),
                ("docs/.hidden", "x"),
                ("scratch/notes.md", "untracked"),
            ],
        );
        std::os::unix::fs::symlink("../docs", root.join("a/docs")).unwrap();
        std::os::unix::fs::symlink("../scratch", root.join("a/scratch")).unwrap();
        git(root, &["init", "-q"]);
        git(root, &["add", "a", "docs"]);
        let (laid, _) = lay(root, &root.join("a"));
        assert_eq!(
            paths(&laid),
            [
                "a/Cargo.toml",
                "a/docs/guide.md",
                "a/docs/index.md",
                "a/scratch",
                "a/src/lib.rs"
            ]
        );
        let guide = &laid.files[1];
        assert_eq!(guide.key, "docs/guide.md", "read from where Git tracks it");
        assert!(matches!(guide.entry, Entry::File { .. }));
        assert!(matches!(laid.files[3].entry, Entry::Symlink { .. }));
    }

    // a source that reads through a link held as itself, one out of the workspace or to files Git
    // doesn't track, would find nothing there in the store, or a secret brought in: it's refused,
    // naming the link, whether it reads the link itself or a file under it.
    #[test]
    fn a_read_through_a_held_link_is_refused_naming_it() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "not for the store").unwrap();
        for (link, target, include, why) in [
            (
                "a/config",
                outside.path().join("secret").to_string_lossy().into_owned(),
                "../config",
                "outside the workspace",
            ),
            (
                "a/sub",
                outside.path().to_string_lossy().into_owned(),
                "../sub/secret",
                "outside the workspace",
            ),
            (
                "a/scratch",
                "../scratch".to_owned(),
                "../scratch/notes.md",
                "don't hold",
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            write(
                root,
                &[
                    ("a/Cargo.toml", "[package]\n"),
                    (
                        "a/src/lib.rs",
                        &format!("pub const S: &str = include_str!(\"{include}\");\n"),
                    ),
                    ("scratch/notes.md", "untracked"),
                ],
            );
            std::os::unix::fs::symlink(&target, root.join(link)).unwrap();
            git(root, &["init", "-q"]);
            git(root, &["add", "a"]);
            let refused = try_lay(root, &root.join("a")).unwrap_err().to_string();
            assert!(
                refused.contains(&format!("the symlink {link},")) && refused.contains(why),
                "{link}: {refused}"
            );
        }
    }

    // a link whose target holds it, or links that lead back to one another, can't be laid out as
    // files: the source is refused, naming the links.
    #[test]
    fn a_link_cycle_is_refused_naming_its_links() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(
            root,
            &[
                ("a/Cargo.toml", "[package]\n"),
                ("a/src/lib.rs", "pub fn f() {}\n"),
            ],
        );
        std::os::unix::fs::symlink(".", root.join("a/itself")).unwrap();
        git(root, &["init", "-q"]);
        git(root, &["add", "."]);
        let refused = try_lay(root, &root.join("a")).unwrap_err().to_string();
        assert!(
            refused.contains("a/itself") && refused.contains("lead back into themselves"),
            "{refused}"
        );

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(
            root,
            &[
                ("a/Cargo.toml", "[package]\n"),
                ("a/src/lib.rs", "pub fn f() {}\n"),
                ("b/keep.md", "x"),
            ],
        );
        std::os::unix::fs::symlink("../b", root.join("a/to-b")).unwrap();
        std::os::unix::fs::symlink("../a/to-b", root.join("b/back")).unwrap();
        git(root, &["init", "-q"]);
        git(root, &["add", "."]);
        let refused = try_lay(root, &root.join("a")).unwrap_err().to_string();
        assert!(
            refused.contains("a/to-b -> b/back"),
            "the chain of links: {refused}"
        );
    }

    // one rule for what a package leaves out, whether Git lists its files or a walk does: a
    // directory under it with a `Cargo.toml` is a package of its own, whatever `cargo metadata`
    // says of it, as Cargo lists a package.
    #[test]
    fn a_nested_package_is_left_out_alike_by_git_and_by_a_walk() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let files = [
            ("a/Cargo.toml", "[package]\n"),
            ("a/src/lib.rs", "pub fn f() {}\n"),
            ("a/examples/standalone/Cargo.toml", "[package]\n"),
            ("a/examples/standalone/src/main.rs", "fn main() {}\n"),
            ("a/target/debug/junk", "x"),
            ("a/.hidden/x", "x"),
        ];
        write(root, &files);
        let (walked, _) = lay(root, &root.join("a"));
        git(root, &["init", "-q"]);
        git(root, &["add", "-f", "."]);
        let (listed, _) = lay(root, &root.join("a"));
        assert_eq!(paths(&walked), ["a/Cargo.toml", "a/src/lib.rs"]);
        assert_eq!(paths(&listed), paths(&walked));
    }

    // a package in a directory its repository ignores is one Git doesn't know, so it's listed whole,
    // as outside every repository: `git ls-files` there succeeds and lists nothing, which would
    // leave the package's source without its files.
    #[test]
    fn a_package_its_repository_ignores_is_listed_whole() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let files = [
            ("scratch/a/Cargo.toml", "[package]\n"),
            ("scratch/a/src/lib.rs", "mod path;\n"),
            ("scratch/a/src/path.rs", "pub fn f() {}\n"),
        ];
        write(root, &files);
        // the workspace is the package, its root inside the other repository's directory.
        let workspace = root.join("scratch/a");
        let (walked, _) = lay(&workspace, &workspace);
        assert_eq!(paths(&walked).len(), 3, "{:?}", paths(&walked));
        assert!(
            paths(&walked)
                .iter()
                .any(|path| path.ends_with("src/path.rs")),
            "{:?}",
            paths(&walked)
        );
        git(root, &["init", "-q"]);
        // neither ignored nor added yet.
        let (unadded, _) = lay(&workspace, &workspace);
        assert_eq!(paths(&unadded), paths(&walked));
        // ignored by an exclude file outside the repository's own, as a user's global one is.
        write(root, &[("excludes", "scratch/\n")]);
        let excludes = root.join("excludes");
        git(
            root,
            &["config", "core.excludesFile", excludes.to_str().unwrap()],
        );
        let (excluded, _) = lay(&workspace, &workspace);
        assert_eq!(paths(&excluded), paths(&walked));
        // ignored by the repository itself, which tracks its ignore file.
        write(root, &[(".gitignore", "scratch/\n")]);
        git(root, &["add", ".gitignore"]);
        let (listed, _) = lay(&workspace, &workspace);
        assert_eq!(paths(&listed), paths(&walked));
    }

    // a member in a directory its repository ignores, under a workspace root Git tracks, is one Git
    // doesn't know either: the root's listing holds none of its files, so it's listed whole.
    #[test]
    fn a_member_its_repository_ignores_is_listed_whole() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let files = [
            ("Cargo.toml", "[workspace]\n"),
            ("scratch/a/Cargo.toml", "[package]\n"),
            ("scratch/a/src/lib.rs", "mod path;\n"),
            ("scratch/a/src/path.rs", "pub fn f() {}\n"),
        ];
        write(root, &files);
        let (walked, _) = lay(root, &root.join("scratch/a"));
        assert_eq!(
            paths(&walked),
            [
                "scratch/a/Cargo.toml",
                "scratch/a/src/lib.rs",
                "scratch/a/src/path.rs"
            ]
        );
        write(root, &[(".gitignore", "scratch/\n")]);
        git(root, &["init", "-q"]);
        git(root, &["add", ".gitignore", "Cargo.toml"]);
        let (listed, _) = lay(root, &root.join("scratch/a"));
        assert_eq!(paths(&listed), paths(&walked));
    }

    // of Git's failures, only "not a git repository" means the directory is listed whole. any other
    // failure inside a repository, a corrupt index here, is an error that says what Git said, never
    // a listing that takes every file.
    #[test]
    fn a_failing_git_inside_a_repository_is_an_error_not_a_listing() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(root, &[("a/Cargo.toml", "[package]\n"), ("a/secret", "x")]);
        git(root, &["init", "-q"]);
        std::fs::write(root.join(".git/index"), "not an index").unwrap();
        let error = try_lay(root, &root.join("a")).expect_err("a corrupt index was listed");
        assert!(error.to_string().contains("git ls-files"), "{error}");
        assert!(error.to_string().contains("index"), "{error}");
    }

    // a tracked file whose name isn't UTF-8 can't be held, so planning stops naming it rather than
    // leave it out of the source.
    #[test]
    fn a_tracked_name_that_isn_t_utf8_is_an_error() {
        use std::os::unix::ffi::OsStrExt;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(root, &[("a/Cargo.toml", "[package]\n")]);
        let odd = root
            .join("a")
            .join(std::ffi::OsStr::from_bytes(b"odd\xff.txt"));
        std::fs::write(odd, "x").unwrap();
        git(root, &["init", "-q"]);
        git(root, &["add", "."]);
        let error = try_lay(root, &root.join("a")).expect_err("a name that isn't UTF-8 was listed");
        assert!(error.to_string().contains("isn't UTF-8"), "{error}");
    }

    // a package can name a file outside its directory, as one that embeds its workspace's schemas
    // does; the source holds that file at the same place relative to the package, so the include
    // resolves inside the store as it does on disk. a directory Git doesn't know is listed whole,
    // less `target`, hidden entries and nested packages.
    #[test]
    fn a_file_included_from_outside_the_package_is_in_its_source_at_the_same_place() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(
            root,
            &[
                ("tools/app/Cargo.toml", "[package]\n"),
                (
                    "tools/app/src/lib.rs",
                    "pub const S: &str = include_str!(\"../../../schemas/a.json\");\n",
                ),
                ("schemas/a.json", "{}"),
                ("tools/app/target/debug/junk", "x"),
                ("tools/app/.hidden", "x"),
                ("tools/app/nested/Cargo.toml", "[package]\n"),
            ],
        );
        let workspace = root.join("tools");
        let (laid, _) = lay(&workspace, &workspace.join("app"));
        assert_eq!(laid.rel, "tools/app");
        assert_eq!(
            paths(&laid),
            [
                "schemas/a.json",
                "tools/app/Cargo.toml",
                "tools/app/src/lib.rs"
            ]
        );
    }

    /// rewrites the workspace's stat cache as if the run that hashed its files began a second from
    /// now, so every file the test wrote is older than it: a test can't set a file's ctime.
    fn aged(root: &Path) {
        let path = caches(root).join("stat.json");
        let mut cache: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let later = SystemTime::now() + Duration::from_secs(1);
        let nanos = later
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        for entry in cache["files"].as_object_mut().unwrap().values_mut() {
            entry["hashed"] = serde_json::Value::from(u64::try_from(nanos).unwrap());
        }
        std::fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();
    }

    // a plan rehashes only what changed: an unchanged file is trusted by its stat, and a changed
    // one is always hashed again, whatever its source shares with others.
    #[test]
    fn a_plan_rehashes_only_the_files_that_changed() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(
            root,
            &[
                ("a/Cargo.toml", "[package]\n"),
                ("a/src/lib.rs", "mod m;\n"),
                ("a/src/m.rs", "pub fn m() {}\n"),
            ],
        );
        let package = root.join("a");
        let (first, hashed) = lay(root, &package);
        assert_eq!(hashed, 3);
        aged(root);
        let (again, hashed) = lay(root, &package);
        assert_eq!(hashed, 0, "an unchanged file was hashed again");
        assert_eq!(again.manifest(), first.manifest());
        write(root, &[("a/src/m.rs", "pub fn m() { }\n")]);
        let (edited, hashed) = lay(root, &package);
        assert_eq!(hashed, 1);
        assert_ne!(edited.manifest(), first.manifest());
    }

    // a source far larger than any buffer is hashed and sent without being held in memory: its
    // file is stat'ed and hashed, its NAR hashed, and the NAR read through the reader a store's
    // add takes, and the process's peak grows by nowhere near its size. the file is sparse, so
    // writing it costs no disk.
    #[test]
    fn a_large_source_is_hashed_and_sent_without_being_held_in_memory() {
        const SIZE: u64 = 64 << 20;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(
            root,
            &[
                ("a/Cargo.toml", "[package]\n"),
                ("a/src/lib.rs", "pub fn f() {}\n"),
            ],
        );
        std::fs::File::create(root.join("a/data.bin"))
            .unwrap()
            .set_len(SIZE)
            .unwrap();
        let before = peak_rss();
        let (laid, _) = lay(root, &root.join("a"));
        let nar = laid.nar().unwrap();
        let read = runtime().block_on(async move {
            use tokio::io::AsyncReadExt;
            let mut reader =
                shikumi_transport::produced(move |mut out| dump_tree(laid.leaves(), &mut out));
            let mut buffer = vec![0; 1 << 16];
            let mut read = 0u64;
            loop {
                let n = reader.read(&mut buffer).await.unwrap();
                if n == 0 {
                    break read;
                }
                read += n as u64;
            }
        });
        let grown = peak_rss().saturating_sub(before);
        assert_eq!(read, nar.size);
        assert!(nar.size > SIZE);
        assert!(
            grown < SIZE / 8,
            "a {SIZE}-byte source raised the peak by {grown} bytes"
        );
    }

    // a plan's inputs keep their trees for as long as they live, whatever else of the scan has
    // gone: a build after an edit, which holds the trees' lock alone while nothing else does,
    // would otherwise remove a tree the plan still shows its units or adds from.
    #[test]
    fn a_plan_s_inputs_keep_their_trees_from_the_next_build_s_sweep() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(
            root,
            &[
                ("Cargo.toml", "[package]\nname = \"p\"\n"),
                ("src/lib.rs", "pub fn f() {}\n"),
            ],
        );
        let caches = caches(root);
        let addressed = |laid: Laid| {
            let nar = laid.nar().unwrap();
            let name = StoreName::new(laid.name.clone()).unwrap();
            let address = StoreDir::default()
                .source_address(&name, nar.hash, References::default())
                .unwrap();
            (laid, nar, address)
        };
        let (laid, nar, address) = addressed(lay(root, root).0);
        let boot = boot_of(root);
        let tree = trees::keep(&caches, &[(&laid, &address)], &[""], &boot)
            .unwrap()
            .remove(0);
        let shown = tree.path().to_owned();
        let sources = Sources {
            fetched: Vec::new(),
            addressed: vec![(Arc::new(laid), nar, address, Some(tree))],
        };
        let inputs = sources.inputs();
        drop(sources);
        write(root, &[("src/lib.rs", "pub fn g() {}\n")]);
        let (edited, _, edited_at) = addressed(lay(root, root).0);
        drop(trees::keep(&caches, &[(&edited, &edited_at)], &[""], &boot).unwrap());
        assert!(shown.exists(), "a tree the plan's inputs show was swept");
        drop(inputs);
        drop(trees::keep(&caches, &[(&edited, &edited_at)], &[""], &boot).unwrap());
        assert!(!shown.exists(), "a tree nothing shows was kept");
    }

    // a temporary NAR cache a killed build left beside the workspace's goes at the next plan.
    #[test]
    fn a_dead_build_s_temporary_nar_cache_is_swept() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(root, &[("a/Cargo.toml", "[package]\n")]);
        let caches = caches(root);
        std::fs::create_dir_all(&caches).unwrap();
        // 2^22 + 1 is above Linux's largest pid, so no process has it.
        let dead = caches.join(format!("nars.json.tmp-{}-0", (1 << 22) + 1));
        std::fs::write(&dead, "x").unwrap();
        let (laid, _) = lay(root, &root.join("a"));
        hash_all(&caches.join("nars.json"), &[laid]).unwrap();
        assert!(!dead.exists(), "a dead build's temporary file was left");
    }
}
