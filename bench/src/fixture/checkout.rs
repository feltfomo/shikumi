//! a checkout fixture: one commit of a real Git repository, built the way a developer's checkout
//! of it is. it can't be regenerated from a seed, so a record names the commit, a digest of the
//! tree it built and, for each edit, the file it rewrote, a digest of the new contents and how
//! many packages it rebuilt; `validate` checks the digests against the repository.
//!
//! each round of a measurement builds the commit afresh. a round whose sources and outputs the
//! store already holds measures a warm store, which a record refuses, so each round has a salt: a
//! `#[used]` static every package's crate root ends with. a comment wouldn't do: it changes a
//! library's metadata but not a linked binary, while a used static stays in every output that
//! links the crate. it adds no dependency edge, so what each edit rebuilds is the same in every
//! round. which files are crate roots is decided from the tree alone, so a record's digest
//! regenerates from the repository and the salt, without Cargo.
//!
//! a checkout fixture's directory holds `repository`, a Git repository with the commit, and, for
//! every edit as [`Edit`] names it, `edits/<edit>/path`, the file it rewrites from the repository's
//! root, and `edits/<edit>/contents`, the file's whole contents after it. a round applies the
//! edits in the order the scenarios run them, so an edit of a file an earlier edit rewrote holds
//! that edit's change too, as a developer's next edit to the same file does.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use sha2::Digest;
use shikumi_contract::{Identifier, Sha256};

use super::rust_workspace::Edit;
use crate::record::Commit;

/// why a checkout fixture couldn't be read, written or planned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutError(String);

impl CheckoutError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for CheckoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CheckoutError {}

/// a checkout fixture's directory.
#[derive(Debug, Clone)]
pub struct Checkout {
    dir: PathBuf,
}

impl Checkout {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn repository(&self) -> PathBuf {
        self.dir.join("repository")
    }

    /// the files `commit` tracks, read from the repository's objects, so what's on disk in the
    /// repository's own worktree doesn't matter.
    pub fn snapshot(&self, commit: &str) -> Result<Snapshot, CheckoutError> {
        Snapshot::read(&self.repository(), commit)
    }

    /// every edit, in [`Edit`]'s order, each checked against `snapshot`: it rewrites a file the
    /// commit tracks to other bytes than the file holds before it, after the edits ahead of it.
    pub fn edits(&self, snapshot: &Snapshot) -> Result<Vec<EditFile>, CheckoutError> {
        let dir = self.dir.join("edits");
        let entries = std::fs::read_dir(&dir).map_err(io_error(&dir))?;
        for entry in entries {
            let name = entry.map_err(io_error(&dir))?.file_name();
            if !Edit::ALL.iter().any(|edit| name == edit.as_str()) {
                return Err(CheckoutError::new(format!(
                    "{} holds {name:?}, which isn't an edit; the edits are {}",
                    dir.display(),
                    Edit::ALL
                        .iter()
                        .map(|e| e.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        }
        let mut edits: Vec<EditFile> = Vec::with_capacity(Edit::ALL.len());
        for &edit in Edit::ALL {
            let at = dir.join(edit.as_str());
            if !at.is_dir() {
                return Err(CheckoutError::new(format!(
                    "the checkout has no {edit} edit: {} is missing",
                    at.display()
                )));
            }
            let path_file = at.join("path");
            let path = std::fs::read_to_string(&path_file).map_err(io_error(&path_file))?;
            let path = path.trim_end_matches('\n').to_owned();
            let contents_file = at.join("contents");
            let contents = std::fs::read(&contents_file).map_err(io_error(&contents_file))?;
            let Some(Entry::File { bytes, .. }) = snapshot.entries.get(&path) else {
                return Err(CheckoutError::new(format!(
                    "the {edit} edit rewrites {path}, which isn't a file commit {} tracks",
                    snapshot.commit
                )));
            };
            let before = edits
                .iter()
                .rev()
                .find(|earlier| earlier.path == path)
                .map_or(bytes, |earlier| &earlier.contents);
            if *before == contents {
                return Err(CheckoutError::new(format!(
                    "the {edit} edit leaves {path} as it was before it"
                )));
            }
            edits.push(EditFile {
                edit,
                path,
                contents,
            });
        }
        Ok(edits)
    }
}

/// a file a commit tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    File { bytes: Vec<u8>, executable: bool },
    Symlink { target: Vec<u8> },
}

/// the files one commit tracks, by their paths from the repository's root.
#[derive(Debug)]
pub struct Snapshot {
    commit: Commit,
    entries: BTreeMap<String, Entry>,
    /// the crate roots a salt is appended to: `src/lib.rs` and `src/main.rs` beside every tracked
    /// `Cargo.toml` that declares a package. a package whose roots are elsewhere isn't salted,
    /// which the runner refuses for a workspace member.
    roots: BTreeSet<String>,
}

impl Snapshot {
    fn read(repository: &Path, commit: &str) -> Result<Self, CheckoutError> {
        let named = format!("{commit}^{{commit}}");
        let hash = git(
            repository,
            &["rev-parse", "--verify", "--end-of-options"],
            &named,
        )?;
        let hash = String::from_utf8(hash)
            .map_err(|_| CheckoutError::new("git rev-parse printed something other than text"))?;
        let commit = Commit::new(hash.trim()).map_err(|e| CheckoutError::new(e.to_string()))?;
        let listing = git(
            repository,
            &["ls-tree", "-r", "-z", "--full-tree"],
            &commit.to_string(),
        )?;
        let mut listed = Vec::new();
        for record in listing.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            listed.push(Listed::parse(record)?);
        }
        let blobs = cat_blobs(repository, listed.iter().map(|l| l.oid.as_str()))?;
        let mut entries = BTreeMap::new();
        for (listed, bytes) in listed.into_iter().zip(blobs) {
            let entry = match listed.mode.as_str() {
                "100644" => Entry::File {
                    bytes,
                    executable: false,
                },
                "100755" => Entry::File {
                    bytes,
                    executable: true,
                },
                "120000" => Entry::Symlink { target: bytes },
                mode => {
                    return Err(CheckoutError::new(format!(
                        "{} is tracked with mode {mode}, a submodule or a kind of file a \
                         checkout fixture can't hold",
                        listed.path
                    )));
                }
            };
            entries.insert(listed.path, entry);
        }
        let roots = roots(&entries);
        Ok(Self {
            commit,
            entries,
            roots,
        })
    }

    pub fn commit(&self) -> &Commit {
        &self.commit
    }

    /// the crate roots a salt is appended to, as paths from the repository's root.
    pub fn roots(&self) -> impl Iterator<Item = &str> {
        self.roots.iter().map(String::as_str)
    }

    /// whether `path` is a crate root the salt is appended to.
    pub fn is_root(&self, path: &str) -> bool {
        self.roots.contains(path)
    }

    /// whether the commit tracks `path` as a file.
    pub fn has_file(&self, path: &str) -> bool {
        matches!(self.entries.get(path), Some(Entry::File { .. }))
    }

    /// `bytes`, the contents of `path`, as a round salted with `salt` writes them.
    pub fn salted<'a>(&self, path: &str, bytes: &'a [u8], salt: u64) -> Cow<'a, [u8]> {
        if self.is_root(path) {
            let mut salted = bytes.to_vec();
            salted.extend_from_slice(super::salt("SHIKUMI_BENCH_SALT", salt).as_bytes());
            Cow::Owned(salted)
        } else {
            Cow::Borrowed(bytes)
        }
    }

    /// the digest of the tree a round salted with `salt` writes. paths and contents are
    /// length-prefixed, and each entry's kind is a byte of its own, so no two trees hash the same
    /// input.
    pub fn digest(&self, salt: u64) -> Sha256 {
        let mut hasher = sha2::Sha256::new();
        for (path, entry) in &self.entries {
            hasher.update((path.len() as u64).to_le_bytes());
            hasher.update(path.as_bytes());
            let (kind, bytes) = match entry {
                Entry::File { bytes, executable } => {
                    (u8::from(*executable), self.salted(path, bytes, salt))
                }
                Entry::Symlink { target } => (2, Cow::Borrowed(target.as_slice())),
            };
            hasher.update([kind]);
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(&bytes);
        }
        Sha256::from_bytes(hasher.finalize().into())
    }

    /// writes the tree a round salted with `salt` builds into `root`, which must not exist yet or
    /// be empty, so the tree holds exactly the commit's files.
    pub fn write_new(&self, root: &Path, salt: u64) -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        if root.exists() && std::fs::read_dir(root)?.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and isn't empty", root.display()),
            ));
        }
        for (path, entry) in &self.entries {
            let target = root.join(path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            match entry {
                Entry::File { bytes, executable } => {
                    std::fs::write(&target, self.salted(path, bytes, salt))?;
                    if *executable {
                        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
                    }
                }
                Entry::Symlink { target: link } => {
                    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(link), &target)?;
                }
            }
        }
        Ok(())
    }
}

/// the crate roots of every package a tracked `Cargo.toml` declares, by Cargo's default layout.
/// a manifest declares a package when one of its lines is the `[package]` table's header.
fn roots(entries: &BTreeMap<String, Entry>) -> BTreeSet<String> {
    let mut roots = BTreeSet::new();
    for (path, entry) in entries {
        let Some(dir) = path.strip_suffix("Cargo.toml") else {
            continue;
        };
        if !(dir.is_empty() || dir.ends_with('/')) {
            continue;
        }
        let Entry::File { bytes, .. } = entry else {
            continue;
        };
        let package = bytes
            .split(|&b| b == b'\n')
            .any(|line| line.trim_ascii() == b"[package]");
        if !package {
            continue;
        }
        for root in ["src/lib.rs", "src/main.rs"] {
            let root = format!("{dir}{root}");
            if matches!(entries.get(&root), Some(Entry::File { .. })) {
                roots.insert(root);
            }
        }
    }
    roots
}

/// one line of `git ls-tree -r -z`: `<mode> <type> <oid>\t<path>`.
struct Listed {
    mode: String,
    oid: String,
    path: String,
}

impl Listed {
    fn parse(record: &[u8]) -> Result<Self, CheckoutError> {
        let malformed = || {
            CheckoutError::new(format!(
                "git ls-tree printed {:?}, which isn't a tree entry",
                String::from_utf8_lossy(record)
            ))
        };
        let tab = record
            .iter()
            .position(|&b| b == b'\t')
            .ok_or_else(malformed)?;
        let head = std::str::from_utf8(&record[..tab]).map_err(|_| malformed())?;
        let path = std::str::from_utf8(&record[tab + 1..]).map_err(|_| {
            CheckoutError::new(format!(
                "{:?} isn't UTF-8, which a record's paths are",
                String::from_utf8_lossy(&record[tab + 1..])
            ))
        })?;
        let mut fields = head.split(' ');
        let (Some(mode), Some(_kind), Some(oid), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(malformed());
        };
        Ok(Self {
            mode: mode.to_owned(),
            oid: oid.to_owned(),
            path: path.to_owned(),
        })
    }
}

/// a Git command in `repository` that ends with `last` and prints what it says, with the user's
/// and the system's configuration left out.
fn git(repository: &Path, args: &[&str], last: &str) -> Result<Vec<u8>, CheckoutError> {
    let output = git_command(repository)
        .args(args)
        .arg(last)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| CheckoutError::new(format!("running git in {}: {e}", repository.display())))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(CheckoutError::new(format!(
            "git {} {last} in {}: {}",
            args.join(" "),
            repository.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

fn git_command(repository: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(repository)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

/// each blob's bytes, in the order `oids` names them, from one `git cat-file --batch`. the names
/// are written from a thread of their own while this one reads, so neither pipe fills while the
/// other waits.
fn cat_blobs<'a>(
    repository: &Path,
    oids: impl Iterator<Item = &'a str> + Send,
) -> Result<Vec<Vec<u8>>, CheckoutError> {
    let failed = |e: io::Error| CheckoutError::new(format!("git cat-file: {e}"));
    let mut child = git_command(repository)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout was piped"));
    let read = std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> io::Result<usize> {
            let mut count = 0;
            for oid in oids {
                stdin.write_all(oid.as_bytes())?;
                stdin.write_all(b"\n")?;
                count += 1;
            }
            Ok(count)
        });
        let mut blobs = Vec::new();
        let mut header = String::new();
        loop {
            header.clear();
            if stdout.read_line(&mut header).map_err(failed)? == 0 {
                break;
            }
            let fields: Vec<&str> = header.trim_end().split(' ').collect();
            let [_, "blob", size] = fields.as_slice() else {
                return Err(CheckoutError::new(format!(
                    "git cat-file printed {:?} where a blob's header belongs",
                    header.trim_end()
                )));
            };
            let size: usize = size.parse().map_err(|_| {
                CheckoutError::new(format!("git cat-file gave a blob the size {size:?}"))
            })?;
            let mut bytes = vec![0; size + 1];
            stdout.read_exact(&mut bytes).map_err(failed)?;
            bytes.pop();
            blobs.push(bytes);
        }
        let written = writer
            .join()
            .expect("writing object names doesn't panic")
            .map_err(failed)?;
        if written == blobs.len() {
            Ok(blobs)
        } else {
            Err(CheckoutError::new(format!(
                "git cat-file gave {} blobs for {written} names",
                blobs.len()
            )))
        }
    });
    let output = child.wait_with_output().map_err(failed)?;
    if !output.status.success() {
        return Err(CheckoutError::new(format!(
            "git cat-file in {}: {}",
            repository.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    read
}

fn io_error(path: &Path) -> impl Fn(io::Error) -> CheckoutError + '_ {
    move |e| CheckoutError::new(format!("{}: {e}", path.display()))
}

/// one edit of a checkout: the file it rewrites, from the repository's root, and the file's whole
/// contents after it, before any salt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditFile {
    pub edit: Edit,
    pub path: String,
    pub contents: Vec<u8>,
}

impl EditFile {
    pub fn digest(&self) -> Sha256 {
        Sha256::of(&self.contents)
    }
}

/// the checkouts `validate` can read, by the label records name them by. each commit's snapshot
/// is read once, however many records name it.
#[derive(Debug, Default)]
pub struct Checkouts {
    dirs: HashMap<Identifier, Checkout>,
    read: Mutex<HashMap<(Identifier, Commit), Arc<Known>>>,
}

/// a commit's snapshot and its edits, as `validate` reads them once per commit.
#[derive(Debug)]
struct Known {
    snapshot: Snapshot,
    edits: Vec<EditFile>,
}

impl Checkouts {
    pub fn insert(&mut self, label: Identifier, checkout: Checkout) {
        self.dirs.insert(label, checkout);
    }

    /// checks that `commit` of the checkout labelled `label`, salted with `salt`, digests to
    /// `digest` and that its edits are `edits`, by path and by digest of their contents, in
    /// [`Edit`]'s order.
    pub fn check(
        &self,
        label: &Identifier,
        commit: &Commit,
        manifest: &str,
        salt: u64,
        digest: Sha256,
        edits: &[(Edit, &str, Sha256)],
    ) -> Result<(), CheckoutError> {
        let checkout = self.dirs.get(label).ok_or_else(|| {
            CheckoutError::new(format!(
                "the record's checkout {label} isn't given; pass --checkout {label}=<dir>"
            ))
        })?;
        let key = (label.clone(), commit.clone());
        let cached = self
            .read
            .lock()
            .expect("no panic holds the read checkouts")
            .get(&key)
            .cloned();
        let read = match cached {
            Some(read) => read,
            None => {
                let snapshot = checkout.snapshot(&commit.to_string())?;
                let edits = checkout.edits(&snapshot)?;
                let read = Arc::new(Known { snapshot, edits });
                self.read
                    .lock()
                    .expect("no panic holds the read checkouts")
                    .insert(key, read.clone());
                read
            }
        };
        if !read.snapshot.has_file(manifest) {
            return Err(CheckoutError::new(format!(
                "commit {commit} of {label} has no manifest {manifest}"
            )));
        }
        let regenerated = read.snapshot.digest(salt);
        if regenerated != digest {
            return Err(CheckoutError::new(format!(
                "the fixture's digest {digest} isn't what commit {commit} of {label} salted with \
                 {salt} gives, {regenerated}"
            )));
        }
        let given: Vec<(Edit, &str, Sha256)> = read
            .edits
            .iter()
            .map(|edit| (edit.edit, edit.path.as_str(), edit.digest()))
            .collect();
        if given != edits {
            return Err(CheckoutError::new(format!(
                "the record's edits aren't the ones {label}'s directory holds: {edits:?} against \
                 {given:?}"
            )));
        }
        Ok(())
    }
}

/// what a selection of a checkout builds: the packages Cargo's own plan for the selection's
/// command compiles, and how many of them each edit rebuilds. `cargo metadata`'s resolve isn't
/// enough, since it unifies features across every target and so names optional dependencies the
/// selection never compiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Graph {
    pub units: u32,
    /// the longest chain of units of different packages, in edges. the unit graph has no
    /// cycles, where packages can: a test's dev-dependency may depend on the package it tests.
    pub depth: u32,
    /// each package's units' names begin with this, `<name>-<version>-`, as the backend names
    /// them.
    pub prefixes: Vec<String>,
    rebuilt: Vec<(Edit, u32)>,
}

impl Graph {
    /// how many packages a build after `edit` compiles: the edited package and every package
    /// with a unit that depends on one of its units, or none for a file rustc never reads.
    pub fn rebuilt(&self, edit: Edit) -> u32 {
        self.rebuilt
            .iter()
            .find(|(of, _)| *of == edit)
            .map(|(_, count)| *count)
            .expect("a graph counts every edit")
    }
}

/// the parts of `cargo metadata --format-version 1` the graph reads: what each package is called
/// and where it is, and which are the workspace's members.
#[derive(Debug, Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_members: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    manifest_path: PathBuf,
}

/// the parts of Cargo's unit graph the graph reads: which package each unit builds, and which
/// units it needs first.
#[derive(Debug, Deserialize)]
struct UnitGraph {
    units: Vec<Unit>,
}

#[derive(Debug, Deserialize)]
struct Unit {
    pkg_id: String,
    dependencies: Vec<UnitDep>,
}

#[derive(Debug, Deserialize)]
struct UnitDep {
    index: usize,
}

/// the graph of the workspace whose repository root is `root`, from Cargo's unit graph for the
/// selection's command and `cargo metadata`. every workspace member has to have a salted crate
/// root, or a round's outputs wouldn't all be new.
pub fn graph(
    unit_graph: &[u8],
    metadata: &[u8],
    root: &Path,
    snapshot: &Snapshot,
    edits: &[EditFile],
) -> Result<Graph, CheckoutError> {
    let units: UnitGraph = serde_json::from_slice(unit_graph)
        .map_err(|e| CheckoutError::new(format!("reading Cargo's unit graph: {e}")))?;
    let metadata: Metadata = serde_json::from_slice(metadata)
        .map_err(|e| CheckoutError::new(format!("reading cargo metadata's output: {e}")))?;
    let index: HashMap<&str, usize> = metadata
        .packages
        .iter()
        .enumerate()
        .map(|(at, package)| (package.id.as_str(), at))
        .collect();
    let at = |id: &str| {
        index.get(id).copied().ok_or_else(|| {
            CheckoutError::new(format!(
                "Cargo plans {id}, which cargo metadata doesn't list"
            ))
        })
    };
    let package_of: Vec<usize> = units
        .units
        .iter()
        .map(|unit| at(&unit.pkg_id))
        .collect::<Result<_, _>>()?;
    for unit in &units.units {
        if let Some(dep) = unit
            .dependencies
            .iter()
            .find(|d| d.index >= units.units.len())
        {
            return Err(CheckoutError::new(format!(
                "Cargo's unit graph names unit {}, past its {} units",
                dep.index,
                units.units.len()
            )));
        }
    }
    let root = root
        .canonicalize()
        .map_err(|e| CheckoutError::new(format!("{}: {e}", root.display())))?;
    let mut member_dirs = Vec::with_capacity(metadata.workspace_members.len());
    for id in &metadata.workspace_members {
        let package = &metadata.packages[at(id)?];
        let dir = package
            .manifest_path
            .parent()
            .and_then(|dir| dir.strip_prefix(&root).ok())
            .and_then(Path::to_str)
            .ok_or_else(|| {
                CheckoutError::new(format!(
                    "{} isn't a UTF-8 path inside the checkout at {}",
                    package.manifest_path.display(),
                    root.display()
                ))
            })?;
        let dir = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        if !["src/lib.rs", "src/main.rs"]
            .iter()
            .any(|file| snapshot.is_root(&format!("{dir}{file}")))
        {
            return Err(CheckoutError::new(format!(
                "workspace member {} has no crate root at {dir}src/lib.rs or {dir}src/main.rs, \
                 so a salt can't make its outputs new",
                package.name
            )));
        }
        member_dirs.push((at(id)?, dir));
    }
    let mut rebuilt = Vec::with_capacity(edits.len());
    for edit in edits {
        let count = match edit.edit {
            Edit::IdenticalOutput => 0,
            Edit::OneFunction | Edit::PublicSignature | Edit::PublicItem => {
                let target = member_dirs
                    .iter()
                    .filter(|(_, dir)| edit.path.starts_with(dir.as_str()))
                    .max_by_key(|(_, dir)| dir.len())
                    .map(|(member, _)| *member)
                    .ok_or_else(|| {
                        CheckoutError::new(format!(
                            "the {} edit's {} isn't in any workspace member",
                            edit.edit, edit.path
                        ))
                    })?;
                dependents(&units.units, &package_of, target)
            }
        };
        rebuilt.push((edit.edit, count));
    }
    let built: BTreeSet<usize> = package_of.iter().copied().collect();
    let mut prefixes: Vec<String> = built
        .iter()
        .map(|&p| {
            let package = &metadata.packages[p];
            format!("{}-{}-", package.name, package.version)
        })
        .collect();
    prefixes.sort_unstable();
    prefixes.dedup();
    if prefixes.len() != built.len() {
        return Err(CheckoutError::new(
            "two packages Cargo plans share a name and version, so their units can't be told \
             apart",
        ));
    }
    Ok(Graph {
        units: u32::try_from(built.len()).unwrap_or(u32::MAX),
        depth: depth(&units.units, &package_of),
        prefixes,
        rebuilt,
    })
}

/// the longest chain of units in edges between different packages. the units are visited in a
/// dependency order worked out here, so the result doesn't rest on the order Cargo lists them in.
fn depth(units: &[Unit], package_of: &[usize]) -> u32 {
    let mut users: Vec<Vec<usize>> = vec![Vec::new(); units.len()];
    let mut waiting: Vec<usize> = units.iter().map(|u| u.dependencies.len()).collect();
    for (at, unit) in units.iter().enumerate() {
        for dep in &unit.dependencies {
            users[dep.index].push(at);
        }
    }
    let mut ready: Vec<usize> = (0..units.len()).filter(|&u| waiting[u] == 0).collect();
    let mut chain = vec![0u32; units.len()];
    let mut deepest = 0;
    while let Some(unit) = ready.pop() {
        deepest = deepest.max(chain[unit]);
        for &user in &users[unit] {
            let step = u32::from(package_of[user] != package_of[unit]);
            chain[user] = chain[user].max(chain[unit] + step);
            waiting[user] -= 1;
            if waiting[user] == 0 {
                ready.push(user);
            }
        }
    }
    deepest
}

/// how many packages have a unit that depends, through any units, on a unit of `target`,
/// `target` itself included.
fn dependents(units: &[Unit], package_of: &[usize], target: usize) -> u32 {
    let mut users: Vec<Vec<usize>> = vec![Vec::new(); units.len()];
    for (at, unit) in units.iter().enumerate() {
        for dep in &unit.dependencies {
            users[dep.index].push(at);
        }
    }
    let mut seen = vec![false; units.len()];
    let mut pending: Vec<usize> = (0..units.len())
        .filter(|&u| package_of[u] == target)
        .collect();
    let mut packages = BTreeSet::new();
    while let Some(unit) = pending.pop() {
        if std::mem::replace(&mut seen[unit], true) {
            continue;
        }
        packages.insert(package_of[unit]);
        pending.extend(&users[unit]);
    }
    u32::try_from(packages.len()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const HUB: &[u8] = b"pub fn api(x: u64) -> u64 {\n    x\n}\n";

    /// a checkout fixture's directory: a repository with a hub, a leaf that depends on it, a
    /// workspace manifest, an executable, a symlink and a file rustc never reads, committed, and
    /// one edit of each kind.
    struct Fixture {
        dir: tempfile::TempDir,
        commit: String,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let repository = dir.path().join("repository");
            let files: [(&str, &[u8]); 7] = [
                (
                    "Cargo.toml",
                    b"[workspace]\nmembers = [\"hub\", \"leaf\"]\n",
                ),
                (
                    "hub/Cargo.toml",
                    b"[package]\nname = \"hub\"\nversion = \"0.1.0\"\n",
                ),
                ("hub/src/lib.rs", HUB),
                ("hub/README.md", b"the hub\n"),
                (
                    "leaf/Cargo.toml",
                    b"[package]\nname = \"leaf\"\nversion = \"0.2.0\"\n",
                ),
                ("leaf/src/main.rs", b"fn main() {}\n"),
                ("run.sh", b"#!/bin/sh\n"),
            ];
            for (path, bytes) in files {
                let path = repository.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, bytes).unwrap();
            }
            std::fs::set_permissions(
                repository.join("run.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            std::os::unix::fs::symlink("hub/README.md", repository.join("README.md")).unwrap();
            for args in [
                &["init", "-q"][..],
                &["add", "."][..],
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@localhost",
                    "commit",
                    "-q",
                    "-m",
                    "fixture",
                ][..],
            ] {
                let status = git_command(&repository).args(args).status().unwrap();
                assert!(
                    status.success(),
                    "git {args:?} failed in the test's repository"
                );
            }
            let commit = git(&repository, &["rev-parse"], "HEAD").unwrap();
            let fixture = Self {
                commit: String::from_utf8(commit).unwrap().trim().to_owned(),
                dir,
            };
            fixture.edit(
                Edit::OneFunction,
                "leaf/src/main.rs",
                b"fn main() { let _ = 1; }\n",
            );
            fixture.edit(
                Edit::PublicSignature,
                "hub/src/lib.rs",
                b"pub fn api(x: u32) {}\n",
            );
            fixture.edit(
                Edit::PublicItem,
                "hub/src/lib.rs",
                b"pub fn api(x: u32) {}\npub fn added() {}\n",
            );
            fixture.edit(Edit::IdenticalOutput, "hub/README.md", b"the hub, edited\n");
            fixture
        }

        fn edit(&self, edit: Edit, path: &str, contents: &[u8]) {
            let at = self.dir.path().join("edits").join(edit.as_str());
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(at.join("path"), format!("{path}\n")).unwrap();
            std::fs::write(at.join("contents"), contents).unwrap();
        }

        fn checkout(&self) -> Checkout {
            Checkout::new(self.dir.path())
        }

        fn snapshot(&self) -> Snapshot {
            self.checkout().snapshot(&self.commit).unwrap()
        }
    }

    fn label() -> Identifier {
        Identifier::new("upstream").unwrap()
    }

    // a round writes the commit's files with the salt on each package's crate roots and nothing
    // else, modes and links as tracked, and the digest is of exactly what it writes.
    #[test]
    fn a_round_writes_the_commit_with_its_salt_on_the_crate_roots() {
        let fixture = Fixture::new();
        let snapshot = fixture.snapshot();
        assert!(snapshot.is_root("hub/src/lib.rs") && snapshot.is_root("leaf/src/main.rs"));
        assert!(!snapshot.is_root("hub/README.md"));
        let out = tempfile::tempdir().unwrap();
        snapshot.write_new(out.path(), 50_000).unwrap();
        let hub = std::fs::read(out.path().join("hub/src/lib.rs")).unwrap();
        assert!(
            hub.starts_with(HUB) && hub.ends_with(b"static SHIKUMI_BENCH_SALT: u64 = 50000;\n")
        );
        assert_eq!(
            std::fs::read(out.path().join("hub/README.md")).unwrap(),
            b"the hub\n"
        );
        let mode = std::fs::metadata(out.path().join("run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "the executable bit was lost");
        assert_eq!(
            std::fs::read_link(out.path().join("README.md")).unwrap(),
            Path::new("hub/README.md")
        );
        assert!(snapshot.write_new(out.path(), 50_000).is_err());
        assert_eq!(snapshot.digest(50_000), snapshot.digest(50_000));
        assert_ne!(snapshot.digest(50_000), snapshot.digest(50_001));
    }

    // validate holds a record to the repository: the digest of the commit with the record's salt,
    // and each edit's path and contents. any of them wrong, or no repository, is refused.
    #[test]
    fn a_digest_or_an_edit_the_repository_does_not_give_is_refused() {
        let fixture = Fixture::new();
        let snapshot = fixture.snapshot();
        let commit = snapshot.commit().clone();
        let edits = fixture.checkout().edits(&snapshot).unwrap();
        let named: Vec<(Edit, &str, Sha256)> = edits
            .iter()
            .map(|e| (e.edit, e.path.as_str(), e.digest()))
            .collect();
        let mut checkouts = Checkouts::default();
        let check = |checkouts: &Checkouts, salt, digest, edits: &[(Edit, &str, Sha256)]| {
            checkouts.check(&label(), &commit, "Cargo.toml", salt, digest, edits)
        };
        let missing = check(&checkouts, 7, snapshot.digest(7), &named).unwrap_err();
        assert!(
            missing.to_string().contains("--checkout upstream=<dir>"),
            "{missing}"
        );
        checkouts.insert(label(), fixture.checkout());
        check(&checkouts, 7, snapshot.digest(7), &named).unwrap();
        let salted = check(&checkouts, 8, snapshot.digest(7), &named).unwrap_err();
        assert!(salted.to_string().contains("salted with 8"), "{salted}");
        let mut other = named.clone();
        other[2].2 = Sha256::of(b"something else");
        let edit = check(&checkouts, 7, snapshot.digest(7), &other).unwrap_err();
        assert!(edit.to_string().contains("aren't the ones"), "{edit}");
        let manifest = checkouts
            .check(
                &label(),
                &commit,
                "x/Cargo.toml",
                7,
                snapshot.digest(7),
                &named,
            )
            .unwrap_err();
        assert!(manifest.to_string().contains("no manifest"), "{manifest}");
    }

    // the edits directory holds every edit once, each rewriting a tracked file to other bytes
    // than it holds before the edit, an earlier edit's included, and nothing else.
    #[test]
    fn the_edits_directory_holds_every_edit_once() {
        let refused = |change: &dyn Fn(&Fixture), expected: &str| {
            let fixture = Fixture::new();
            change(&fixture);
            let error = fixture
                .checkout()
                .edits(&fixture.snapshot())
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(expected),
                "{error:?} doesn't say {expected:?}"
            );
        };
        let fixture = Fixture::new();
        let edits = fixture.checkout().edits(&fixture.snapshot()).unwrap();
        let order: Vec<Edit> = edits.iter().map(|e| e.edit).collect();
        assert_eq!(order, Edit::ALL);
        refused(
            &|f| {
                let gone = f.dir.path().join("edits/identical-output");
                std::fs::remove_file(gone.join("path")).unwrap();
                std::fs::remove_file(gone.join("contents")).unwrap();
                std::fs::remove_dir(gone).unwrap();
            },
            "has no identical-output edit",
        );
        refused(
            &|f| std::fs::create_dir(f.dir.path().join("edits/rename")).unwrap(),
            "isn't an edit",
        );
        refused(
            &|f| f.edit(Edit::OneFunction, "leaf/src/new.rs", b"x"),
            "isn't a file commit",
        );
        refused(
            &|f| f.edit(Edit::IdenticalOutput, "hub/README.md", b"the hub\n"),
            "as it was before it",
        );
        refused(
            &|f| {
                f.edit(
                    Edit::PublicSignature,
                    "leaf/src/main.rs",
                    b"fn main() { let _ = 1; }\n",
                )
            },
            "as it was before it",
        );
        let stacked = Fixture::new();
        stacked.edit(
            Edit::PublicSignature,
            "leaf/src/main.rs",
            b"fn main() { let _ = 2; }\n",
        );
        stacked.checkout().edits(&stacked.snapshot()).unwrap();
    }

    /// `cargo metadata`'s output for the fixture, with a registry crate, an optional one no
    /// selection compiles and a test helper.
    fn metadata(root: &Path) -> Vec<u8> {
        let package = |name: &str, version: &str, dir: &str| {
            serde_json::json!({
                "id": format!("{name} {version}"),
                "name": name,
                "version": version,
                "manifest_path": root.join(dir).join("Cargo.toml"),
            })
        };
        serde_json::to_vec(&serde_json::json!({
            "packages": [
                package("hub", "0.1.0", "hub"),
                package("leaf", "0.2.0", "leaf"),
                package("registry", "1.0.0", "registry"),
                package("helper", "2.0.0", "helper"),
                package("optional", "3.0.0", "optional"),
            ],
            "workspace_members": ["hub 0.1.0", "leaf 0.2.0"],
        }))
        .unwrap()
    }

    /// a unit graph of `units`, each its package and the indices it depends on.
    fn unit_graph(units: &[(&str, &[usize])]) -> Vec<u8> {
        let units: Vec<serde_json::Value> = units
            .iter()
            .map(|(pkg, deps)| {
                let deps: Vec<serde_json::Value> = deps
                    .iter()
                    .map(|index| serde_json::json!({ "index": index }))
                    .collect();
                serde_json::json!({ "pkg_id": pkg, "dependencies": deps })
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({ "version": 1, "units": units })).unwrap()
    }

    /// what `cargo build` plans: the registry crate, the hub's library on it, the leaf's binary
    /// on the hub.
    const BUILD: &[(&str, &[usize])] = &[
        ("registry 1.0.0", &[]),
        ("hub 0.1.0", &[0]),
        ("leaf 0.2.0", &[1]),
    ];

    /// what `cargo test --no-run` plans besides: the helper on the hub's library, and the hub's
    /// test harness on the helper and the hub, so the packages close a cycle the units don't.
    const TESTS: &[(&str, &[usize])] = &[
        ("registry 1.0.0", &[]),
        ("hub 0.1.0", &[0]),
        ("leaf 0.2.0", &[1]),
        ("helper 2.0.0", &[1]),
        ("hub 0.1.0", &[0, 3]),
    ];

    // a selection builds the packages Cargo plans for it and no others, an optional dependency
    // the metadata names included; an edit rebuilds its package and every package with a unit
    // that depends on one of its units; the chain counts units across packages.
    #[test]
    fn a_selection_s_graph_counts_what_each_edit_rebuilds() {
        let fixture = Fixture::new();
        let snapshot = fixture.snapshot();
        let edits = fixture.checkout().edits(&snapshot).unwrap();
        let root = fixture.dir.path().join("repository");
        let metadata = metadata(&root.canonicalize().unwrap());
        let of = |units| graph(&unit_graph(units), &metadata, &root, &snapshot, &edits).unwrap();
        let counts = |g: &Graph| Edit::ALL.iter().map(|e| g.rebuilt(*e)).collect::<Vec<_>>();
        let build = of(BUILD);
        assert_eq!((build.units, build.depth), (3, 2));
        assert_eq!(
            build.prefixes,
            ["hub-0.1.0-", "leaf-0.2.0-", "registry-1.0.0-"]
        );
        assert_eq!(counts(&build), [1, 2, 2, 0]);
        let tests = of(TESTS);
        assert_eq!((tests.units, tests.depth), (4, 3));
        assert_eq!(counts(&tests), [1, 3, 3, 0]);
    }

    // a member whose crate roots the salt doesn't reach would build the same outputs every round,
    // so the graph refuses it.
    #[test]
    fn a_member_the_salt_does_not_reach_is_refused() {
        let fixture = Fixture::new();
        let snapshot = fixture.snapshot();
        let edits = fixture.checkout().edits(&snapshot).unwrap();
        let root = fixture.dir.path().join("repository");
        let mut metadata: serde_json::Value =
            serde_json::from_slice(&metadata(&root.canonicalize().unwrap())).unwrap();
        metadata["workspace_members"]
            .as_array_mut()
            .unwrap()
            .push("registry 1.0.0".into());
        let metadata = serde_json::to_vec(&metadata).unwrap();
        let error = graph(&unit_graph(BUILD), &metadata, &root, &snapshot, &edits).unwrap_err();
        assert!(error.to_string().contains("member registry"), "{error}");
    }
}
