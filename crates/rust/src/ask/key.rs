//! the plan cache's key: every input Cargo's planning reads, as one list of typed inputs, each
//! kept as it was seen when Cargo read it, and how each is seen again. which inputs a plan reads
//! is `discover`'s.

use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use shikumi_derivation::{Sha256, StoreDir};
use shikumi_parallel::rayon::prelude::*;
use shikumi_stat::Stat;

use super::Caller;
use crate::{Selection, Toolchain};

shikumi_contract::closed_set! {
    /// what an input of the key is. a test changes each in turn and expects a re-plan, so a kind
    /// added here fails that test until it says how to change one.
    InputKind {
        Executable = "executable": "the program asking, by its file, so another Shikumi re-plans",
        Toolchain = "toolchain": "the store paths of the rustc, builder and cargo planning runs",
        Selection = "selection": "which of the workspace's targets the build makes",
        Manifest = "manifest": "the manifest the build was asked about",
        Directory = "directory": "where the build runs, which Cargo's config search starts from",
        Variable = "variable": "a variable of the caller's that Cargo or rustc can read",
        Content = "content": "a file Cargo reads, by its bytes, or that it's missing",
        Presence = "presence": "whether a path Cargo tests is a file, a directory or missing",
        Listing = "listing": "the entries of a directory Cargo lists",
    }
}

/// one input, as it was seen. every stat in it follows symlinks, as Cargo's reads do, so a link
/// moved to another file shows as another inode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Input {
    Executable {
        path: String,
        file: Stat,
    },
    Toolchain {
        rustc: String,
        builder: String,
        cargo: String,
    },
    Selection {
        selection: Selection,
    },
    Manifest {
        path: String,
    },
    Directory {
        path: String,
    },
    Variable {
        name: String,
        value: String,
    },
    Content {
        path: String,
        seen: Content,
    },
    Presence {
        path: String,
        seen: Kind,
    },
    Listing {
        path: String,
        seen: Listed,
    },
}

impl Input {
    pub(super) fn kind(&self) -> InputKind {
        match self {
            Self::Executable { .. } => InputKind::Executable,
            Self::Toolchain { .. } => InputKind::Toolchain,
            Self::Selection { .. } => InputKind::Selection,
            Self::Manifest { .. } => InputKind::Manifest,
            Self::Directory { .. } => InputKind::Directory,
            Self::Variable { .. } => InputKind::Variable,
            Self::Content { .. } => InputKind::Content,
            Self::Presence { .. } => InputKind::Presence,
            Self::Listing { .. } => InputKind::Listing,
        }
    }

    /// whether a read still holds on disk. a file holds when its stat or its bytes are the same,
    /// a directory when its stat or its entries are, and a path when it's still what it was. a
    /// question input is compared whole elsewhere, so it always holds here.
    fn holds(&self) -> bool {
        match self {
            Self::Content { path, seen } => {
                let path = Path::new(path);
                match (seen, Looked::at(path)) {
                    (Content::File { stat, digest }, Looked::File(now)) => {
                        now == *stat || Content::digest(path).ok() == Some(*digest)
                    }
                    (seen, now) => Content::of(now).as_ref() == Some(seen),
                }
            }
            Self::Presence { path, seen } => Looked::at(Path::new(path)).kind() == *seen,
            Self::Listing { path, seen } => {
                let path = Path::new(path);
                match (seen, Looked::at(path)) {
                    (Listed::Directory { stat, entries }, Looked::Directory(now)) => {
                        now == *stat || Listed::entries(path).ok().as_ref() == Some(entries)
                    }
                    (seen, now) => Listed::of(now).as_ref() == Some(seen),
                }
            }
            _ => true,
        }
    }

    /// the input seen again, reusing `self`'s digest or entries where the stat is unchanged.
    fn again(&self) -> io::Result<Self> {
        Ok(match self {
            Self::Content { path, seen } => Self::Content {
                path: path.clone(),
                seen: Content::see(Path::new(path), Some(seen))?,
            },
            Self::Presence { path, .. } => Self::Presence {
                path: path.clone(),
                seen: Kind::of(Path::new(path)),
            },
            Self::Listing { path, seen } => Self::Listing {
                path: path.clone(),
                seen: Listed::see(Path::new(path), Some(seen))?,
            },
            other => other.clone(),
        })
    }

    /// whether the input's stat can't be trusted to show a change made since `began`, when a
    /// run started reading, by [`Stat::racy`]'s rule.
    fn racy(&self, began: i128) -> bool {
        match self {
            Self::Content {
                seen: Content::File { stat, .. },
                ..
            }
            | Self::Listing {
                seen: Listed::Directory { stat, .. },
                ..
            } => stat.racy(Some(began)),
            _ => false,
        }
    }
}

/// what one stat of a path says, following symlinks, with the stat where a read keeps it.
enum Looked {
    Missing,
    File(Stat),
    Directory(Stat),
    Other,
}

impl Looked {
    fn at(path: &Path) -> Self {
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => Self::File(Stat::of(&metadata)),
            Ok(metadata) if metadata.is_dir() => Self::Directory(Stat::of(&metadata)),
            Ok(_) => Self::Other,
            Err(_) => Self::Missing,
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Missing => Kind::Missing,
            Self::File(_) => Kind::File,
            Self::Directory(_) => Kind::Directory,
            Self::Other => Kind::Other,
        }
    }
}

/// a file Cargo reads. a path that can't be stat'ed is missing, as Cargo's own `exists` says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Content {
    Missing,
    File {
        stat: Stat,
        digest: Sha256,
    },
    /// a directory or anything else that isn't a regular file.
    Other,
}

impl Content {
    /// what a path that isn't a regular file is seen as. none for a file, which has a digest.
    fn of(looked: Looked) -> Option<Self> {
        match looked {
            Looked::Missing => Some(Self::Missing),
            Looked::File(_) => None,
            Looked::Directory(_) | Looked::Other => Some(Self::Other),
        }
    }

    fn digest(path: &Path) -> io::Result<Sha256> {
        Ok(Sha256::digest(&std::fs::read(path)?))
    }

    /// the file at `path`, with its digest when it's a regular file. the digest is `previous`'s
    /// when its stat hasn't moved, so an unchanged file isn't read again.
    pub(super) fn see(path: &Path, previous: Option<&Self>) -> io::Result<Self> {
        let stat = match Looked::at(path) {
            Looked::File(stat) => stat,
            other => return Ok(Self::of(other).expect("only a file has a digest")),
        };
        Ok(match previous {
            Some(Self::File {
                stat: before,
                digest,
            }) if *before == stat => Self::File {
                stat,
                digest: *digest,
            },
            _ => Self::File {
                stat,
                digest: Self::digest(path)?,
            },
        })
    }

    /// the file at `path` with the bytes the digest was taken of, for a reader that also parses
    /// them, so what's parsed is what's keyed.
    pub(super) fn read(path: &Path) -> io::Result<(Self, Option<Vec<u8>>)> {
        let stat = match Looked::at(path) {
            Looked::File(stat) => stat,
            other => return Ok((Self::of(other).expect("only a file has a digest"), None)),
        };
        let bytes = std::fs::read(path)?;
        let digest = Sha256::digest(&bytes);
        Ok((Self::File { stat, digest }, Some(bytes)))
    }
}

/// what a path Cargo tests for is, following symlinks, as `Path::exists`, `is_file` and `is_dir`
/// do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Kind {
    Missing,
    File,
    Directory,
    Other,
}

impl Kind {
    pub(super) fn of(path: &Path) -> Self {
        Looked::at(path).kind()
    }
}

/// a directory Cargo lists, with each entry's own type, as `DirEntry::file_type` gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Listed {
    Missing,
    Directory { stat: Stat, entries: Vec<Entry> },
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub(super) name: String,
    pub(super) is: EntryKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum EntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

impl Listed {
    /// what a path that isn't a directory is seen as. none for a directory, which has entries.
    fn of(looked: Looked) -> Option<Self> {
        match looked {
            Looked::Missing => Some(Self::Missing),
            Looked::Directory(_) => None,
            Looked::File(_) | Looked::Other => Some(Self::Other),
        }
    }

    /// the entries, by name, or an error naming the one that isn't UTF-8.
    fn entries(path: &Path) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|name| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} isn't UTF-8", Path::new(&name).display()),
                )
            })?;
            let kind = entry.file_type()?;
            let is = if kind.is_file() {
                EntryKind::File
            } else if kind.is_dir() {
                EntryKind::Directory
            } else if kind.is_symlink() {
                EntryKind::Symlink
            } else {
                EntryKind::Other
            };
            entries.push(Entry { name, is });
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    /// the directory at `path` as it lists, from `previous` when its stat hasn't moved.
    pub(super) fn see(path: &Path, previous: Option<&Self>) -> io::Result<Self> {
        let stat = match Looked::at(path) {
            Looked::Directory(stat) => stat,
            other => return Ok(Self::of(other).expect("only a directory has entries")),
        };
        let entries = match previous {
            Some(Self::Directory {
                stat: before,
                entries,
            }) if *before == stat => entries.clone(),
            _ => Self::entries(path)?,
        };
        Ok(Self::Directory { stat, entries })
    }
}

/// what makes a plan one the cache can't key or keep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unkeyed {
    /// neither CARGO_HOME nor HOME is set, so Cargo's home comes from the user database.
    NoHome,
    /// the running program's file can't be found, so an upgrade couldn't be told apart.
    NoExecutable,
    /// a path or a keyed variable that isn't UTF-8, which the key holds as text.
    NotUtf8(String),
    /// a config's `paths` overrides, or `paths` or `patch` set through the environment.
    Overrides,
    /// a target set in a config or the environment, which can name a target spec file.
    Target,
    /// rustflags with an `@file` argument, whose file rustc reads.
    ArgumentFile,
    /// a workspace member pattern with `**`, which can match anywhere below it.
    RecursiveGlob,
    /// a manifest or config that doesn't parse, which Cargo read anyway.
    Unparsed(String),
    /// an input changed while Cargo read it, or in the same tick as it started.
    Changed,
    /// Cargo planned from a manifest or a target the read set doesn't name.
    Uncovered(String),
    /// the cache's directory can't be written.
    Unwritable(String),
    /// reading an input failed.
    Unread(String),
}

impl std::fmt::Display for Unkeyed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoHome => f.write_str("neither CARGO_HOME nor HOME is set"),
            Self::NoExecutable => f.write_str("the running program's file can't be found"),
            Self::NotUtf8(what) => write!(f, "{what} isn't UTF-8"),
            Self::Overrides => {
                f.write_str("Cargo's `paths` or `patch` come from where it can't key")
            }
            Self::Target => f.write_str("a build target is set"),
            Self::ArgumentFile => f.write_str("rustflags name an argument file"),
            Self::RecursiveGlob => f.write_str("a workspace member pattern has `**`"),
            Self::Unparsed(path) => write!(f, "{path} doesn't parse"),
            Self::Changed => f.write_str("an input changed while Cargo read it"),
            Self::Uncovered(path) => write!(f, "Cargo read {path}, which the key doesn't name"),
            Self::Unwritable(detail) => write!(f, "the cache can't be written: {detail}"),
            Self::Unread(detail) => write!(f, "an input couldn't be read: {detail}"),
        }
    }
}

/// a pattern a variable's name matches.
#[derive(Debug, Clone, Copy)]
enum Named {
    Prefix(&'static str),
    Suffix(&'static str),
    Exact(&'static str),
}

/// the caller's variables Cargo's planning can read, and the rustc that it and the backend run.
/// any other variable reaches the processes too, and nothing in them reads it.
///
/// - Cargo 1.99.0 and 1.100.0 read every CARGO_ variable as config (`src/context/mod.rs`), and
///   RUSTC, RUSTFLAGS, RUSTDOC and the RUSTUP_ ones by name.
/// - Cargo reads HOME for CARGO_HOME's default (`crates/home/src/env.rs`), PATH for the tools it
///   names, and GIT_ for git sources.
/// - rustc reads RUSTC_ and RUST_ variables, and SDKROOT and the *_DEPLOYMENT_TARGET ones on
///   Apple targets.
/// - the loader reads LD_ and DYLD_.
const VARIABLES: &[Named] = &[
    Named::Prefix("CARGO"),
    Named::Prefix("__CARGO"),
    Named::Prefix("RUST"),
    Named::Prefix("GIT_"),
    Named::Prefix("LD_"),
    Named::Prefix("DYLD_"),
    Named::Suffix("_DEPLOYMENT_TARGET"),
    Named::Exact("HOME"),
    Named::Exact("PATH"),
    Named::Exact("SDKROOT"),
];

pub(super) fn keyed(name: &[u8]) -> bool {
    VARIABLES.iter().any(|named| match named {
        Named::Prefix(prefix) => name.starts_with(prefix.as_bytes()),
        Named::Suffix(suffix) => name.ends_with(suffix.as_bytes()),
        Named::Exact(exact) => name == exact.as_bytes(),
    })
}

/// the question's inputs: what's asked of `manifest`, by whom and where, with the caller's keyed
/// variables in name order.
pub(super) fn question(
    caller: &Caller,
    dir: &StoreDir,
    toolchain: &Toolchain,
    selection: Selection,
    manifest: &Path,
) -> Result<Vec<Input>, Unkeyed> {
    let program = caller.program.as_deref().ok_or(Unkeyed::NoExecutable)?;
    let file = std::fs::metadata(program).map_err(|_| Unkeyed::NoExecutable)?;
    let mut inputs = vec![
        Input::Executable {
            path: text(program)?,
            file: Stat::of(&file),
        },
        Input::Toolchain {
            rustc: dir.display(&toolchain.rustc).to_string(),
            builder: dir.display(&toolchain.builder).to_string(),
            cargo: text(&toolchain.cargo)?,
        },
        Input::Selection { selection },
        Input::Manifest {
            path: text(manifest)?,
        },
        Input::Directory {
            path: text(&caller.cwd)?,
        },
    ];
    let mut variables = Vec::new();
    for (name, value) in &caller.environment {
        if keyed(name.as_bytes()) {
            let name = name
                .to_str()
                .ok_or_else(|| Unkeyed::NotUtf8(format!("{}", Path::new(name).display())))?;
            let value = value
                .to_str()
                .ok_or_else(|| Unkeyed::NotUtf8(format!("the value of {name}")))?;
            variables.push(Input::Variable {
                name: name.to_owned(),
                value: value.to_owned(),
            });
        }
    }
    variables.sort_unstable_by(|a, b| match (a, b) {
        (Input::Variable { name: a, .. }, Input::Variable { name: b, .. }) => a.cmp(b),
        _ => std::cmp::Ordering::Equal,
    });
    inputs.extend(variables);
    Ok(inputs)
}

/// the first read in `reads` that no longer holds, by its kind, seen on the data-parallel pool.
pub(super) fn first_changed(reads: &[Input]) -> Option<InputKind> {
    reads
        .par_iter()
        .with_min_len(shikumi_parallel::least(shikumi_parallel::STAT))
        .find_map_first(|read| (!read.holds()).then(|| read.kind()))
}

/// the reads seen again after Cargo ran, which hold only if every one is exactly as it was seen
/// before it ran, and none was changed at or after `began`, when the reads were first seen.
pub(super) fn settled(reads: &[Input], began: i128) -> Result<(), Unkeyed> {
    let again: Vec<io::Result<Input>> = reads
        .par_iter()
        .with_min_len(shikumi_parallel::least(shikumi_parallel::STAT))
        .map(Input::again)
        .collect();
    for (before, after) in reads.iter().zip(again) {
        let after = after.map_err(|error| Unkeyed::Unread(error.to_string()))?;
        if after != *before || after.racy(began) {
            return Err(Unkeyed::Changed);
        }
    }
    Ok(())
}

pub(super) fn text(path: &Path) -> Result<String, Unkeyed> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Unkeyed::NotUtf8(format!("{}", path.display())))
}
