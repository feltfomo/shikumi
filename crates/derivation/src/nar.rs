//! NAR serialization of a file tree, held in memory or on disk, and its recursive sha256: the
//! bytes a content-addressed source is hashed and sent as.
//!
//! the format follows `dumpPath` in CppNix 2.35.3 `src/libutil/archive.cc`: length-prefixed
//! strings padded to eight bytes, and directory entries in byte order of their names.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::Sha256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NarNode {
    Regular { executable: bool, contents: Vec<u8> },
    Symlink { target: String },
    Directory(BTreeMap<String, NarNode>),
}

/// a serialized NAR and the hash a daemon checks it against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nar {
    pub bytes: Vec<u8>,
    pub hash: Sha256,
}

impl Nar {
    /// a NAR's bytes with their hash.
    pub fn of(bytes: Vec<u8>) -> Self {
        let hash = Sha256::digest(&bytes);
        Self { bytes, hash }
    }
}

impl NarNode {
    pub fn regular(executable: bool, contents: Vec<u8>) -> Self {
        Self::Regular {
            executable,
            contents,
        }
    }

    /// a directory of regular files, each at its slash-separated path inside it, with the
    /// directories between made as they're needed.
    pub fn directory_of<'a>(files: impl IntoIterator<Item = (&'a str, Vec<u8>)>) -> Self {
        fn insert(entries: &mut BTreeMap<String, NarNode>, path: &str, contents: Vec<u8>) {
            match path.split_once('/') {
                None => {
                    entries.insert(path.to_owned(), NarNode::regular(false, contents));
                }
                Some((first, rest)) => {
                    let entry = entries
                        .entry(first.to_owned())
                        .or_insert_with(|| NarNode::Directory(BTreeMap::new()));
                    if let NarNode::Directory(inner) = entry {
                        insert(inner, rest, contents);
                    }
                }
            }
        }
        let mut entries = BTreeMap::new();
        for (path, contents) in files {
            insert(&mut entries, path, contents);
        }
        Self::Directory(entries)
    }

    /// checks every entry name and symlink target, so a tree that can't exist on disk is refused
    /// before it's hashed.
    fn validate(&self) -> Result<(), NarError> {
        match self {
            Self::Regular { .. } => Ok(()),
            Self::Symlink { target } if target.is_empty() || target.contains('\0') => {
                Err(NarError::SymlinkTarget(target.clone()))
            }
            Self::Symlink { .. } => Ok(()),
            Self::Directory(entries) => {
                for (name, node) in entries {
                    if name.is_empty()
                        || name == "."
                        || name == ".."
                        || name.contains('/')
                        || name.contains('\0')
                    {
                        return Err(NarError::EntryName(name.clone()));
                    }
                    node.validate()?;
                }
                Ok(())
            }
        }
    }

    /// serializes and hashes the tree, refusing one no filesystem can hold: its address would be
    /// one no daemon produces.
    pub fn to_nar(&self) -> Result<Nar, NarError> {
        self.validate()?;
        let mut writer = NarWriter::default();
        writer.string(b"nix-archive-1");
        writer.node(self);
        let hash = Sha256::digest(&writer.bytes);
        Ok(Nar {
            bytes: writer.bytes,
            hash,
        })
    }
}

/// the NAR of the file tree at `path` on disk, written as it's read, without the tree held in
/// memory beside it: regular files with their executable bit, symlinks with their targets, and
/// directories with their entries in byte order of their names. it reads the disk and doesn't
/// hash, so a caller runs it where blocking is fine and hashes the bytes where computing is.
pub fn dump(path: &Path) -> io::Result<Vec<u8>> {
    let mut writer = NarWriter::default();
    writer.string(b"nix-archive-1");
    writer.path(path)?;
    Ok(writer.bytes)
}

#[derive(Debug, Default)]
struct NarWriter {
    bytes: Vec<u8>,
}

impl NarWriter {
    fn raw(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    fn string(&mut self, bytes: &[u8]) {
        let len = u64::try_from(bytes.len()).expect("a length in memory fits in u64");
        self.raw(&len.to_le_bytes());
        self.raw(bytes);
        let padding = (8 - bytes.len() % 8) % 8;
        self.raw(&[0u8; 8][..padding]);
    }

    fn path(&mut self, path: &Path) -> io::Result<()> {
        let meta = std::fs::symlink_metadata(path)?;
        let kind = meta.file_type();
        self.string(b"(");
        self.string(b"type");
        if kind.is_symlink() {
            self.string(b"symlink");
            self.string(b"target");
            self.string(std::fs::read_link(path)?.as_os_str().as_bytes());
        } else if kind.is_dir() {
            self.string(b"directory");
            let mut entries = std::fs::read_dir(path)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            entries.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            for name in entries {
                self.string(b"entry");
                self.string(b"(");
                self.string(b"name");
                self.string(name.as_bytes());
                self.string(b"node");
                self.path(&path.join(&name))?;
                self.string(b")");
            }
        } else if kind.is_file() {
            self.string(b"regular");
            if meta.permissions().mode() & 0o100 != 0 {
                self.string(b"executable");
                self.string(b"");
            }
            self.string(b"contents");
            self.file(path, meta.len())?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} is neither a file, a directory nor a symlink, so no NAR holds it",
                    path.display()
                ),
            ));
        }
        self.string(b")");
        Ok(())
    }

    /// a file's contents as a NAR string, read straight into the NAR's buffer.
    fn file(&mut self, path: &Path, len: u64) -> io::Result<()> {
        self.raw(&len.to_le_bytes());
        let start = self.bytes.len();
        std::fs::File::open(path)?.read_to_end(&mut self.bytes)?;
        let read = (self.bytes.len() - start) as u64;
        if read != len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} changed while it was read: {read} bytes, not {len}",
                    path.display()
                ),
            ));
        }
        let padding = (8 - (read % 8) as usize) % 8;
        self.raw(&[0u8; 8][..padding]);
        Ok(())
    }

    fn node(&mut self, node: &NarNode) {
        self.string(b"(");
        self.string(b"type");
        match node {
            NarNode::Regular {
                executable,
                contents,
            } => {
                self.string(b"regular");
                if *executable {
                    self.string(b"executable");
                    self.string(b"");
                }
                self.string(b"contents");
                self.string(contents);
            }
            NarNode::Symlink { target } => {
                self.string(b"symlink");
                self.string(b"target");
                self.string(target.as_bytes());
            }
            NarNode::Directory(entries) => {
                self.string(b"directory");
                for (name, child) in entries {
                    self.string(b"entry");
                    self.string(b"(");
                    self.string(b"name");
                    self.string(name.as_bytes());
                    self.string(b"node");
                    self.node(child);
                    self.string(b")");
                }
            }
        }
        self.string(b")");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NarError {
    EntryName(String),
    SymlinkTarget(String),
}

impl fmt::Display for NarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EntryName(name) => write!(
                f,
                "'{name}' can't be a directory entry name: it's empty, '.', '..', or holds '/' or NUL"
            ),
            Self::SymlinkTarget(target) => {
                write!(f, "symlink target {target:?} is empty or holds NUL")
            }
        }
    }
}

impl std::error::Error for NarError {}

#[cfg(test)]
mod tests {
    use super::*;

    // a NAR written from disk is the same bytes as the tree it holds, serialized from memory:
    // entries in byte order, the executable bit, a symlink's target, and a nested directory.
    #[test]
    fn a_tree_on_disk_dumps_as_its_nar() {
        let directory = tempfile::tempdir().unwrap();
        let out = directory.path().join("out");
        std::fs::create_dir_all(out.join("lib")).unwrap();
        std::fs::write(out.join("plain"), b"p").unwrap();
        std::fs::write(out.join("lib/inner"), b"nine bytes").unwrap();
        std::fs::write(out.join("tool"), b"t").unwrap();
        std::fs::set_permissions(out.join("tool"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("plain", out.join("link")).unwrap();
        let expected = NarNode::Directory(BTreeMap::from([
            (
                "lib".to_owned(),
                NarNode::directory_of([("inner", b"nine bytes".to_vec())]),
            ),
            (
                "link".to_owned(),
                NarNode::Symlink {
                    target: "plain".to_owned(),
                },
            ),
            ("plain".to_owned(), NarNode::regular(false, b"p".to_vec())),
            ("tool".to_owned(), NarNode::regular(true, b"t".to_vec())),
        ]))
        .to_nar()
        .unwrap();
        assert_eq!(Nar::of(dump(&out).unwrap()), expected);
    }

    // `nix-hash --type sha256 --base32` (recursive by default) of a file holding "hello\n" on Lix
    // 2.95.4. a change here moves every source path and every recursive fixed output.
    #[test]
    fn a_regular_file_hashes_as_nix_hash_does() {
        let nar = NarNode::regular(false, b"hello\n".to_vec())
            .to_nar()
            .unwrap();
        assert_eq!(
            nar.hash.to_base32(),
            "04zwf782yjwnh3q6hz5izfd6jyip8kgw6g6yj43fiqhbyhdd0dqw"
        );
        assert_eq!(nar.bytes.len() % 8, 0);
    }

    // the same for a directory with an executable, a symlink and a subdirectory, on Lix 2.95.4.
    #[test]
    fn a_directory_hashes_as_nix_hash_does() {
        let tree = NarNode::Directory(BTreeMap::from([
            (
                "run".to_owned(),
                NarNode::regular(true, b"#!/bin/sh\n".to_vec()),
            ),
            (
                "link".to_owned(),
                NarNode::Symlink {
                    target: "run".to_owned(),
                },
            ),
            (
                "sub".to_owned(),
                NarNode::Directory(BTreeMap::from([(
                    "data".to_owned(),
                    NarNode::regular(false, Vec::new()),
                )])),
            ),
        ]));
        assert_eq!(
            tree.to_nar().unwrap().hash.to_base32(),
            "1bfh1v2a65d038zxqf58729lcqmlsa30zx2qvb7vr77hjv4ghmgb"
        );
    }

    #[test]
    fn impossible_entry_names_are_refused() {
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            let tree = NarNode::Directory(BTreeMap::from([(
                bad.to_owned(),
                NarNode::regular(false, Vec::new()),
            )]));
            assert_eq!(tree.to_nar(), Err(NarError::EntryName(bad.to_owned())));
        }
    }
}
