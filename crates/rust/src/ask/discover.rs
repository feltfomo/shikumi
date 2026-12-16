//! the read set: the files, paths and directories Cargo's planning reads for a workspace, found by
//! Cargo 1.99.0's and 1.100.0's own rules before it runs, each seen as it is then. each rule below
//! names the upstream file it follows. where a rule depends on Cargo's judgement, such as which
//! ancestor is the workspace's root, every candidate is read, so the set is never smaller than
//! Cargo's; what a rule can't cover makes the plan unkeyed instead.
//!
//! a path is taken out of its `.` and `..` lexically, as Cargo's `normalize_path` does (Cargo
//! 1.99.0 and 1.100.0 `crates/cargo-util/src/paths.rs`), so the paths the key names are the ones
//! Cargo's metadata names.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use shikumi_parallel::rayon::prelude::*;
use shikumi_rust_builder::normalize;
use toml::{Table, Value};

use super::Caller;
use super::key::{Content, EntryKind, Input, InputKind, Kind, Listed, Unkeyed, text};
use crate::metadata::Metadata;

/// the dependency tables a manifest names path dependencies in, at its top level, under
/// `target.<cfg>` and under `workspace` (Cargo 1.99.0 and 1.100.0 `src/workspace/parser/mod.rs`).
const DEPENDENCY_TABLES: [&str; 5] = [
    "dependencies",
    "dev-dependencies",
    "dev_dependencies",
    "build-dependencies",
    "build_dependencies",
];

/// the directories whose entries are targets Cargo infers (Cargo 1.99.0 and 1.100.0
/// `src/workspace/parser/targets.rs`, `infer_from_directory`).
const TARGET_DIRECTORIES: [&str; 4] = ["src/bin", "examples", "tests", "benches"];

/// the files whose existence a package's manifest is read against: its build script, its readme
/// and its inferred library and binary (Cargo 1.99.0 and 1.100.0 `src/workspace/parser/targets.rs`,
/// `normalize_build`, `inferred_lib`, `inferred_bins`; `src/workspace/parser/mod.rs`,
/// `DEFAULT_README_FILES`).
const PACKAGE_FILES: [&str; 6] = [
    "build.rs",
    "README.md",
    "README.txt",
    "README",
    "src/lib.rs",
    "src/main.rs",
];

/// the target arrays whose entries can name their own path.
const TARGET_ARRAYS: [&str; 4] = ["bin", "example", "test", "bench"];

/// every input Cargo's planning reads for `manifest`, asked by `caller`, in the order it was
/// found.
pub(super) fn discover(caller: &Caller, manifest: &Path) -> Result<Vec<Input>, Unkeyed> {
    let cwd = caller.cwd.as_path();
    let mut discovery = Discovery::default();
    for (name, value) in &caller.environment {
        let name = name.to_string_lossy();
        if name == "CARGO_BUILD_TARGET" {
            return Err(Unkeyed::Target);
        }
        if name == "CARGO_PATHS" || name.starts_with("CARGO_PATCH_") {
            return Err(Unkeyed::Overrides);
        }
        if name.contains("RUSTFLAGS") && argument_file(&value.to_string_lossy()) {
            return Err(Unkeyed::ArgumentFile);
        }
    }
    let home = cargo_home(caller).ok_or(Unkeyed::NoHome)?;
    // Cargo 1.99.0 and 1.100.0 `src/context/mod.rs`, `walk_tree`: from the working directory up,
    // then the home.
    for directory in cwd.ancestors() {
        discovery.configs(&directory.join(".cargo"))?;
    }
    discovery.configs(&home)?;
    let manifest = normalize(&cwd.join(manifest));
    // which configs' rustflags apply turns on where the repository's root is, the nearest
    // directory holding `.git` (`crate::rustflags::repository`), so each candidate is keyed.
    for directory in manifest.ancestors().skip(1) {
        discovery.presence(&directory.join(".git"))?;
    }
    discovery.manifests.push(manifest);
    // breadth first, a level of manifests at a time, each level's read side by side against what
    // earlier levels found, then merged in the level's order: the reads come out as one manifest
    // after another would find them, whichever finishes first.
    let mut level = std::mem::take(&mut discovery.manifests);
    while !level.is_empty() {
        level.retain(|manifest| discovery.parsed.insert(manifest.clone()));
        let found: Vec<Result<Found, Unkeyed>> = level
            .par_iter()
            .map(|manifest| {
                let mut one = Discovery {
                    before: Some(&discovery),
                    ..Discovery::default()
                };
                one.manifest(manifest)?;
                Ok((one.reads, one.manifests))
            })
            .collect();
        level = Vec::new();
        for one in found {
            let (reads, manifests) = one?;
            for read in reads {
                if discovery.seen.insert(seen_as(&read)) {
                    discovery.reads.push(read);
                }
            }
            level.extend(manifests);
        }
    }
    Ok(discovery.reads)
}

/// the Cargo home `caller`'s Cargo reads, as Cargo 1.99.0 and 1.100.0 find it
/// (`crates/home/src/env.rs`, `cargo_home_with_cwd_env`): CARGO_HOME, relative to the working
/// directory, then HOME's `.cargo`. none without HOME, when the home comes from the user
/// database, which isn't read.
pub(crate) fn cargo_home(caller: &Caller) -> Option<PathBuf> {
    let variable = |wanted: &str| {
        caller
            .environment
            .iter()
            .rev()
            .find(|(name, value)| name == wanted && !(wanted == "CARGO_HOME" && value.is_empty()))
            .map(|(_, value)| PathBuf::from(value))
    };
    match (variable("CARGO_HOME"), variable("HOME")) {
        (Some(home), _) => Some(normalize(&caller.cwd.join(home))),
        (None, Some(user)) => Some(normalize(&user.join(".cargo"))),
        (None, None) => None,
    }
}

/// one manifest's reads, and the manifests they lead to.
type Found = (Vec<Input>, Vec<PathBuf>);

/// what [`Discovery::first`] knows a read by.
fn seen_as(read: &Input) -> (InputKind, PathBuf) {
    let path = match read {
        Input::Content { path, .. }
        | Input::Presence { path, .. }
        | Input::Listing { path, .. } => path,
        other => unreachable!("discovery reads only files and directories, not {other:?}"),
    };
    (read.kind(), PathBuf::from(path))
}

/// whether rustflags, as Cargo splits them, name an argument file. the encoded form splits on
/// 0x1f and the plain one on whitespace; splitting on both finds every argument of either.
fn argument_file(flags: &str) -> bool {
    flags
        .split(|c: char| c == '\u{1f}' || c.is_whitespace())
        .any(|flag| flag.starts_with('@'))
}

/// what discovery has found: the reads in the order found, which of them it has seen, the
/// manifests still to read, and the manifests read. reading one manifest of a level, it has
/// `before`, what the levels above found, which it looks in and never changes.
#[derive(Debug, Default)]
struct Discovery<'a> {
    before: Option<&'a Discovery<'a>>,
    reads: Vec<Input>,
    seen: HashSet<(InputKind, PathBuf)>,
    manifests: Vec<PathBuf>,
    parsed: HashSet<PathBuf>,
}

impl Discovery<'_> {
    /// whether `path` is read as `kind` for the first time, which it then isn't again.
    fn first(&mut self, kind: InputKind, path: &Path) -> bool {
        let key = (kind, path.to_path_buf());
        !self.before.is_some_and(|before| before.seen.contains(&key)) && self.seen.insert(key)
    }

    /// whether `path` was read as `kind`, here or above.
    fn has_seen(&self, kind: InputKind, path: &Path) -> bool {
        let key = (kind, path.to_path_buf());
        self.seen.contains(&key) || self.before.is_some_and(|before| before.seen.contains(&key))
    }

    /// whether the manifest at `path` was read, here or above.
    fn has_parsed(&self, path: &Path) -> bool {
        self.parsed.contains(path)
            || self
                .before
                .is_some_and(|before| before.parsed.contains(path))
    }

    /// the file at `path`, kept as a read, with its bytes when it's a regular file and this is
    /// the first time it's read.
    fn content(&mut self, path: &Path) -> Result<Option<Vec<u8>>, Unkeyed> {
        if !self.first(InputKind::Content, path) {
            return Ok(None);
        }
        let (seen, bytes) = Content::read(path).map_err(|error| unread(path, &error))?;
        self.reads.push(Input::Content {
            path: text(path)?,
            seen,
        });
        Ok(bytes)
    }

    fn presence(&mut self, path: &Path) -> Result<(), Unkeyed> {
        if self.first(InputKind::Presence, path) {
            self.reads.push(Input::Presence {
                path: text(path)?,
                seen: Kind::of(path),
            });
        }
        Ok(())
    }

    /// the directory at `path`, kept as a read, with its entries.
    fn listing(&mut self, path: &Path) -> Result<Vec<super::key::Entry>, Unkeyed> {
        let seen = Listed::see(path, None).map_err(|error| unread(path, &error))?;
        let entries = match &seen {
            Listed::Directory { entries, .. } => entries.clone(),
            Listed::Missing | Listed::Other => Vec::new(),
        };
        if self.first(InputKind::Listing, path) {
            self.reads.push(Input::Listing {
                path: text(path)?,
                seen,
            });
        }
        Ok(entries)
    }

    /// a directory Cargo looks for configuration in: `config`, else `config.toml` (Cargo 1.99.0 and
    /// 1.100.0 `src/context/mod.rs`, `get_file_path`). both are keyed, and the one Cargo reads is
    /// read.
    fn configs(&mut self, directory: &Path) -> Result<(), Unkeyed> {
        let plain = directory.join("config");
        let with_extension = directory.join("config.toml");
        let plain_bytes = self.content(&plain)?;
        let other_bytes = self.content(&with_extension)?;
        match (plain_bytes, Kind::of(&plain)) {
            (Some(bytes), _) => self.config(&plain, &bytes),
            (None, Kind::Missing) => match other_bytes {
                Some(bytes) => self.config(&with_extension, &bytes),
                None => Ok(()),
            },
            (None, _) => Ok(()),
        }
    }

    /// a config file's own reads: the files it includes, and the paths it patches with (Cargo
    /// 1.99.0 and 1.100.0 `src/context/mod.rs`, `load_includes`, `include_paths`, `ConfigInclude`;
    /// `src/context/value.rs`, `Definition::root`).
    fn config(&mut self, path: &Path, bytes: &[u8]) -> Result<(), Unkeyed> {
        let table = parse(path, bytes)?;
        if table.contains_key("paths") {
            return Err(Unkeyed::Overrides);
        }
        if let Some(Value::Table(build)) = table.get("build")
            && build.contains_key("target")
        {
            return Err(Unkeyed::Target);
        }
        if rustflags_name_a_file(&table) {
            return Err(Unkeyed::ArgumentFile);
        }
        let directory = path.parent().unwrap_or(Path::new("/"));
        if let Some(Value::Array(includes)) = table.get("include") {
            for include in includes {
                let named = match include {
                    Value::String(named) => Some(named),
                    Value::Table(include) => match include.get("path") {
                        Some(Value::String(named)) => Some(named),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(named) = named {
                    let included = normalize(&directory.join(named));
                    if let Some(bytes) = self.content(&included)? {
                        self.config(&included, &bytes)?;
                    }
                }
            }
        }
        if let Some(Value::Table(patches)) = table.get("patch") {
            let root = directory.parent().unwrap_or(Path::new("/"));
            for source in patches.values() {
                if let Value::Table(source) = source {
                    for patch in source.values() {
                        self.path_dependency(root, patch);
                    }
                }
            }
        }
        Ok(())
    }

    /// a manifest and everything its reading reads. its level reads each manifest once.
    fn manifest(&mut self, path: &Path) -> Result<(), Unkeyed> {
        let Some(bytes) = self.content(path)? else {
            return Ok(());
        };
        let table = parse(path, &bytes)?;
        let directory = path.parent().unwrap_or(Path::new("/")).to_path_buf();
        // Cargo 1.99.0 and 1.100.0 `src/workspace/workspace.rs`, `find_root_iter`: a manifest that
        // isn't a root looks for one in every directory above its own. each found is read as a
        // manifest, since which one is the root is Cargo's to judge.
        for ancestor in directory.ancestors().skip(1) {
            let above = ancestor.join("Cargo.toml");
            if self.has_parsed(&above) || self.has_seen(InputKind::Content, &above) {
                continue;
            }
            if Kind::of(&above) == Kind::File {
                self.manifests.push(above);
            } else {
                self.content(&above)?;
            }
        }
        if let Some(Value::Table(package)) = table.get("package") {
            self.package(&directory, package, &table)?;
            if let Some(Value::String(root)) = package.get("workspace") {
                self.manifests
                    .push(normalize(&directory.join(root).join("Cargo.toml")));
            }
        }
        if let Some(Value::Table(workspace)) = table.get("workspace") {
            self.workspace(&directory, workspace)?;
        }
        self.dependencies(&directory, &table);
        if let Some(Value::Table(targets)) = table.get("target") {
            for target in targets.values() {
                if let Value::Table(target) = target {
                    self.dependencies(&directory, target);
                }
            }
        }
        for (key, depth) in [("patch", 2), ("replace", 1)] {
            if let Some(value) = table.get(key) {
                for entry in nested(value, depth) {
                    self.path_dependency(&directory, entry);
                }
            }
        }
        Ok(())
    }

    /// a workspace root's members, its shared dependencies and its lock (Cargo 1.99.0 and 1.100.0
    /// `src/workspace/workspace.rs`, `find_members`, `members_paths`, `expand_member_path`).
    fn workspace(&mut self, directory: &Path, workspace: &Table) -> Result<(), Unkeyed> {
        for key in ["members", "default-members"] {
            if let Some(Value::Array(patterns)) = workspace.get(key) {
                for pattern in patterns {
                    if let Value::String(pattern) = pattern {
                        self.members(directory, pattern)?;
                    }
                }
            }
        }
        if let Some(Value::Table(dependencies)) = workspace.get("dependencies") {
            for dependency in dependencies.values() {
                self.path_dependency(directory, dependency);
            }
        }
        self.content(&directory.join("Cargo.lock"))?;
        Ok(())
    }

    /// the directories a member pattern can match: each component with a glob character is
    /// every entry of the directory it's in, so an entry added there shows in its listing, and
    /// each literal component is followed as it is.
    fn members(&mut self, directory: &Path, pattern: &str) -> Result<(), Unkeyed> {
        if pattern.contains("**") {
            return Err(Unkeyed::RecursiveGlob);
        }
        let full = directory.join(pattern);
        let mut candidates = vec![PathBuf::new()];
        for component in full.components() {
            let part = component.as_os_str();
            let wild = part.to_string_lossy().contains(['*', '?', '[']);
            let mut next = Vec::new();
            for candidate in candidates {
                if wild {
                    for entry in self.listing(&candidate)? {
                        next.push(candidate.join(entry.name));
                    }
                } else {
                    next.push(candidate.join(part));
                }
            }
            candidates = next;
        }
        for candidate in candidates {
            self.manifests
                .push(normalize(&candidate.join("Cargo.toml")));
        }
        Ok(())
    }

    fn dependencies(&mut self, directory: &Path, table: &Table) {
        for key in DEPENDENCY_TABLES {
            if let Some(Value::Table(dependencies)) = table.get(key) {
                for dependency in dependencies.values() {
                    self.path_dependency(directory, dependency);
                }
            }
        }
    }

    /// a dependency's manifest, when it names a path.
    fn path_dependency(&mut self, directory: &Path, dependency: &Value) {
        if let Value::Table(dependency) = dependency
            && let Some(Value::String(path)) = dependency.get("path")
        {
            self.manifests
                .push(normalize(&directory.join(path).join("Cargo.toml")));
        }
    }

    /// what Cargo tests on disk to read a package's targets (Cargo 1.99.0 and 1.100.0
    /// `src/workspace/parser/targets.rs`): its inferred files, the legacy `src/<name>.rs` for each
    /// name it could stand for, every entry of the directories it infers targets from, and every
    /// path the manifest names for a target.
    fn package(&mut self, directory: &Path, package: &Table, table: &Table) -> Result<(), Unkeyed> {
        self.presence(directory)?;
        for file in PACKAGE_FILES {
            self.presence(&directory.join(file))?;
        }
        let mut names = Vec::new();
        if let Some(Value::String(name)) = package.get("name") {
            names.push(name.clone());
            names.push(name.replace('-', "_"));
        }
        let mut named = |target: &Table| {
            if let Some(Value::String(name)) = target.get("name") {
                names.push(name.clone());
            }
        };
        if let Some(Value::Table(lib)) = table.get("lib") {
            named(lib);
        }
        if let Some(Value::Array(bins)) = table.get("bin") {
            for bin in bins {
                if let Value::Table(bin) = bin {
                    named(bin);
                }
            }
        }
        for name in names {
            self.presence(&directory.join("src").join(format!("{name}.rs")))?;
        }
        for relative in TARGET_DIRECTORIES {
            let listed = directory.join(relative);
            for entry in self.listing(&listed)? {
                let path = listed.join(&entry.name);
                if matches!(entry.is, EntryKind::Directory | EntryKind::Symlink) {
                    self.presence(&path.join("main.rs"))?;
                }
                if entry.is == EntryKind::Symlink || entry.name.ends_with(".rs") {
                    self.presence(&path)?;
                }
            }
        }
        let mut paths = Vec::new();
        if let Some(Value::String(build)) = package.get("build") {
            paths.push(build.clone());
        }
        if let Some(Value::Table(lib)) = table.get("lib")
            && let Some(Value::String(path)) = lib.get("path")
        {
            paths.push(path.clone());
        }
        for key in TARGET_ARRAYS {
            if let Some(Value::Array(targets)) = table.get(key) {
                for target in targets {
                    if let Value::Table(target) = target
                        && let Some(Value::String(path)) = target.get("path")
                    {
                        paths.push(path.clone());
                    }
                }
            }
        }
        for path in paths {
            self.presence(&normalize(&directory.join(path)))?;
        }
        Ok(())
    }
}

/// the values `depth` tables down: a `[patch.<source>.<name>]` entry is two down, a
/// `[replace."<id>"]` one.
fn nested(value: &Value, depth: usize) -> Vec<&Value> {
    if depth == 0 {
        return vec![value];
    }
    match value {
        Value::Table(table) => table
            .values()
            .flat_map(|value| nested(value, depth - 1))
            .collect(),
        _ => Vec::new(),
    }
}

/// whether any `rustflags` in a config, at any depth (`build`, `host`, `target.<triple>`,
/// `target.<cfg>`), names an argument file.
fn rustflags_name_a_file(table: &Table) -> bool {
    table.iter().any(|(key, value)| {
        (key == "rustflags"
            && match value {
                Value::String(flags) => argument_file(flags),
                Value::Array(flags) => flags
                    .iter()
                    .any(|flag| matches!(flag, Value::String(flag) if flag.starts_with('@'))),
                _ => false,
            })
            || matches!(value, Value::Table(table) if rustflags_name_a_file(table))
    })
}

fn parse(path: &Path, bytes: &[u8]) -> Result<Table, Unkeyed> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| toml::from_str::<Table>(text).ok())
        .ok_or_else(|| Unkeyed::Unparsed(path.display().to_string()))
}

fn unread(path: &Path, error: &std::io::Error) -> Unkeyed {
    Unkeyed::Unread(format!("{}: {error}", path.display()))
}

/// whether every manifest and target Cargo planned from is in `reads`: the workspace's root
/// manifest and lock, each path package's manifest and each of its targets' files.
pub(super) fn covered(reads: &[Input], metadata: &Metadata) -> Result<(), Unkeyed> {
    let mut contents = HashSet::new();
    let mut presences = HashSet::new();
    for read in reads {
        match read {
            Input::Content { path, .. } => {
                contents.insert(Path::new(path));
            }
            Input::Presence { path, .. } => {
                presences.insert(Path::new(path));
            }
            _ => {}
        }
    }
    let root = &metadata.workspace_root;
    let mut wanted: Vec<(&HashSet<&Path>, PathBuf)> = vec![
        (&contents, root.join("Cargo.toml")),
        (&contents, root.join("Cargo.lock")),
    ];
    for package in metadata
        .packages
        .iter()
        .filter(|package| package.origin() == crate::metadata::Origin::Path)
    {
        wanted.push((&contents, normalize(&package.manifest_path)));
        for target in &package.targets {
            wanted.push((&presences, normalize(&target.src_path)));
        }
    }
    match wanted
        .into_iter()
        .find(|(set, path)| !set.contains(path.as_path()))
    {
        Some((_, path)) => Err(Unkeyed::Uncovered(path.display().to_string())),
        None => Ok(()),
    }
}
