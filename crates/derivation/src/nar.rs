//! NAR serialization of a file tree, held in memory, on disk, or chosen file by file from disk,
//! and its recursive sha256: the bytes a content-addressed source is hashed and sent as. a NAR
//! read back from a store is restored to disk by [`restore`].
//!
//! the format follows `dumpPath` in CppNix 2.35.3 `src/libutil/archive.cc`: length-prefixed
//! strings padded to eight bytes, and directory entries in byte order of their names.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use crate::Sha256;

/// the NAR format's words, which the writer writes and the reader expects.
const MAGIC: &[u8] = b"nix-archive-1";
const OPEN: &[u8] = b"(";
const CLOSE: &[u8] = b")";
const TYPE: &[u8] = b"type";
const REGULAR: &[u8] = b"regular";
const EXECUTABLE: &[u8] = b"executable";
const CONTENTS: &[u8] = b"contents";
const SYMLINK: &[u8] = b"symlink";
const TARGET: &[u8] = b"target";
const DIRECTORY: &[u8] = b"directory";
const ENTRY: &[u8] = b"entry";
const NAME: &[u8] = b"name";
const NODE: &[u8] = b"node";

/// the zero bytes after a string of `len` bytes, which pad it to eight.
fn padding(len: u64) -> usize {
    ((8 - len % 8) % 8) as usize
}

/// whether `name` can be a directory entry: not empty, `.` or `..`, and holding neither `/` nor
/// NUL, so it names one entry inside its directory and nothing outside it.
fn entry_name_ok(name: &[u8]) -> bool {
    !(name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0))
}

/// whether `target` can be a symlink's: not empty and holding no NUL, which no filesystem stores.
fn symlink_target_ok(target: &[u8]) -> bool {
    !(target.is_empty() || target.contains(&0))
}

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
            Self::Symlink { target } if !symlink_target_ok(target.as_bytes()) => {
                Err(NarError::SymlinkTarget(target.clone()))
            }
            Self::Symlink { .. } => Ok(()),
            Self::Directory(entries) => {
                for (name, node) in entries {
                    if !entry_name_ok(name.as_bytes()) {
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
        let mut writer = NarWriter { out: Vec::new() };
        writer
            .string(MAGIC)
            .and_then(|()| writer.node(self))
            .expect("writing to memory doesn't fail");
        let hash = Sha256::digest(&writer.out);
        Ok(Nar {
            bytes: writer.out,
            hash,
        })
    }
}

/// the NAR of the file tree at `path` on disk, written as it's read, without the tree held in
/// memory beside it: regular files with their executable bit, symlinks with their targets, and
/// directories with their entries in byte order of their names. it reads the disk and doesn't
/// hash, so a caller runs it where blocking is fine and hashes the bytes where computing is.
pub fn dump(path: &Path) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    dump_into(path, &mut out)?;
    Ok(out)
}

/// [`dump`], writing the NAR into `out` as it's read: a file's contents go through a buffer, so
/// the NAR is never whole in memory.
pub fn dump_into(path: &Path, out: &mut impl Write) -> io::Result<()> {
    let mut writer = NarWriter { out };
    writer.string(MAGIC)?;
    writer.path(path)
}

/// one entry of a tree [`dump_tree`] writes: a regular file whose contents are read from disk, or a
/// symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leaf<'a> {
    File {
        /// where its contents are read from, which needn't be where the tree puts it.
        path: &'a Path,
        executable: bool,
        /// the sha256 its contents had when the caller hashed them, if it did: contents that
        /// read otherwise are refused as changed, so the NAR is the one the digests describe.
        digest: Option<Sha256>,
    },
    Symlink {
        target: &'a [u8],
    },
}

/// the NAR of a directory holding exactly `leaves`, each at its slash-separated path inside it,
/// with the directories between made as they're needed, written into `out` as it's read: a
/// file's contents stream from disk through a buffer, so neither a file nor the NAR is ever whole
/// in memory. a path given twice, a path that's both a file and a directory, or a name or target
/// no filesystem holds is refused before anything is written.
pub fn dump_tree<'a>(
    leaves: impl IntoIterator<Item = (&'a str, Leaf<'a>)>,
    out: &mut impl Write,
) -> io::Result<()> {
    let tree = Tree::of(leaves)?;
    let mut writer = NarWriter { out };
    writer.string(MAGIC)?;
    writer.tree(&tree)
}

/// the names of a tree [`dump_tree`] writes, in byte order of their names as a NAR lists them.
enum Tree<'a> {
    Directory(BTreeMap<&'a [u8], Tree<'a>>),
    Leaf(Leaf<'a>),
}

impl<'a> Tree<'a> {
    fn of(leaves: impl IntoIterator<Item = (&'a str, Leaf<'a>)>) -> io::Result<Self> {
        let mut root = BTreeMap::new();
        for (path, leaf) in leaves {
            if let Leaf::Symlink { target } = leaf
                && !symlink_target_ok(target)
            {
                return Err(invalid(format!(
                    "{path} is a symlink to {:?}, which no filesystem holds",
                    String::from_utf8_lossy(target)
                )));
            }
            let mut names = path.split('/').map(str::as_bytes).peekable();
            let mut at = &mut root;
            while let Some(name) = names.next() {
                if !entry_name_ok(name) {
                    return Err(invalid(format!(
                        "{path} has an entry no directory can hold"
                    )));
                }
                if names.peek().is_none() {
                    if at.insert(name, Tree::Leaf(leaf)).is_some() {
                        return Err(invalid(format!("{path} is in the tree twice")));
                    }
                    break;
                }
                match at
                    .entry(name)
                    .or_insert_with(|| Tree::Directory(BTreeMap::new()))
                {
                    Tree::Directory(inner) => at = inner,
                    Tree::Leaf(_) => {
                        return Err(invalid(format!("{path} is inside a file of the tree")));
                    }
                }
            }
        }
        Ok(Self::Directory(root))
    }
}

/// a writer passing everything to `inner` and hashing it on the way, so a NAR streamed to a file
/// has its hash and size when it's written, in the one pass.
#[derive(Debug)]
pub struct Hashing<W> {
    inner: W,
    hasher: sha2::Sha256,
    written: u64,
}

impl<W: Write> Hashing<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: <sha2::Sha256 as sha2::Digest>::new(),
            written: 0,
        }
    }

    /// what was written: its hash, its size, and the writer it went to.
    pub fn finish(self) -> (Sha256, u64, W) {
        let hash = Sha256::from_bytes(sha2::Digest::finalize(self.hasher).into());
        (hash, self.written, self.inner)
    }
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        sha2::Digest::update(&mut self.hasher, &bytes[..written]);
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// writes a NAR into `out` as it serializes it, so a tree on disk streams to wherever `out` sends
/// it, a file or a hash, without the NAR held in memory.
#[derive(Debug, Default)]
struct NarWriter<W> {
    out: W,
}

impl<W: Write> NarWriter<W> {
    fn raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)
    }

    fn string(&mut self, bytes: &[u8]) -> io::Result<()> {
        let len = u64::try_from(bytes.len()).expect("a length in memory fits in u64");
        self.raw(&len.to_le_bytes())?;
        self.raw(bytes)?;
        self.raw(&[0u8; 8][..padding(len)])
    }

    fn path(&mut self, path: &Path) -> io::Result<()> {
        let meta = std::fs::symlink_metadata(path)?;
        let kind = meta.file_type();
        self.string(OPEN)?;
        self.string(TYPE)?;
        if kind.is_symlink() {
            self.string(SYMLINK)?;
            self.string(TARGET)?;
            self.string(std::fs::read_link(path)?.as_os_str().as_bytes())?;
        } else if kind.is_dir() {
            self.string(DIRECTORY)?;
            let mut entries = std::fs::read_dir(path)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            entries.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            for name in entries {
                self.string(ENTRY)?;
                self.string(OPEN)?;
                self.string(NAME)?;
                self.string(name.as_bytes())?;
                self.string(NODE)?;
                self.path(&path.join(&name))?;
                self.string(CLOSE)?;
            }
        } else if kind.is_file() {
            self.string(REGULAR)?;
            if meta.permissions().mode() & 0o100 != 0 {
                self.string(EXECUTABLE)?;
                self.string(b"")?;
            }
            self.string(CONTENTS)?;
            self.file(path, meta.len(), None)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} is neither a file, a directory nor a symlink, so no NAR holds it",
                    path.display()
                ),
            ));
        }
        self.string(CLOSE)?;
        Ok(())
    }

    /// a file's contents as a NAR string, copied from the file to `out` through a buffer, and held
    /// to `digest` when there is one.
    fn file(&mut self, path: &Path, len: u64, digest: Option<&Sha256>) -> io::Result<()> {
        self.raw(&len.to_le_bytes())?;
        let mut source = std::fs::File::open(path)?.take(len + 1);
        let read = match digest {
            None => io::copy(&mut source, &mut self.out)?,
            Some(digest) => {
                let mut hashing = Hashing::new(&mut self.out);
                let read = io::copy(&mut source, &mut hashing)?;
                if hashing.finish().0 != *digest {
                    return Err(invalid(format!(
                        "{} changed while it was read",
                        path.display()
                    )));
                }
                read
            }
        };
        if read != len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} changed while it was read: {read} bytes, not {len}",
                    path.display()
                ),
            ));
        }
        self.raw(&[0u8; 8][..padding(read)])
    }

    fn tree(&mut self, tree: &Tree<'_>) -> io::Result<()> {
        self.string(OPEN)?;
        self.string(TYPE)?;
        match tree {
            Tree::Leaf(Leaf::File {
                path,
                executable,
                digest,
            }) => {
                self.string(REGULAR)?;
                if *executable {
                    self.string(EXECUTABLE)?;
                    self.string(b"")?;
                }
                self.string(CONTENTS)?;
                let len = std::fs::metadata(path)?.len();
                self.file(path, len, digest.as_ref())?;
            }
            Tree::Leaf(Leaf::Symlink { target }) => {
                self.string(SYMLINK)?;
                self.string(TARGET)?;
                self.string(target)?;
            }
            Tree::Directory(entries) => {
                self.string(DIRECTORY)?;
                for (name, child) in entries {
                    self.string(ENTRY)?;
                    self.string(OPEN)?;
                    self.string(NAME)?;
                    self.string(name)?;
                    self.string(NODE)?;
                    self.tree(child)?;
                    self.string(CLOSE)?;
                }
            }
        }
        self.string(CLOSE)
    }

    fn node(&mut self, node: &NarNode) -> io::Result<()> {
        self.string(OPEN)?;
        self.string(TYPE)?;
        match node {
            NarNode::Regular {
                executable,
                contents,
            } => {
                self.string(REGULAR)?;
                if *executable {
                    self.string(EXECUTABLE)?;
                    self.string(b"")?;
                }
                self.string(CONTENTS)?;
                self.string(contents)?;
            }
            NarNode::Symlink { target } => {
                self.string(SYMLINK)?;
                self.string(TARGET)?;
                self.string(target.as_bytes())?;
            }
            NarNode::Directory(entries) => {
                self.string(DIRECTORY)?;
                for (name, child) in entries {
                    self.string(ENTRY)?;
                    self.string(OPEN)?;
                    self.string(NAME)?;
                    self.string(name.as_bytes())?;
                    self.string(NODE)?;
                    self.node(child)?;
                    self.string(CLOSE)?;
                }
            }
        }
        self.string(CLOSE)
    }
}

/// the longest string a NAR may hold where it names something rather than holding a file's
/// contents: a directory entry, a symlink target, or a keyword.
const NAME_MAX: u64 = 4096;

/// writes the file tree the NAR read from `nar` holds at `dest`, which mustn't exist yet: regular
/// files, executable or not, symlinks and directories, as the NAR names them. a file's contents
/// stream from the reader to the disk without the whole NAR in memory. an entry name that could
/// leave `dest`, such as `..` or one holding `/`, is refused, and so is anything the format
/// doesn't allow; whatever was written before a refusal is the caller's to remove.
pub fn restore(nar: &mut impl Read, dest: &Path) -> io::Result<()> {
    let mut reader = NarReader { inner: nar };
    reader.expect(MAGIC)?;
    reader.node(dest)
}

struct NarReader<'a, R> {
    inner: &'a mut R,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

impl<R: Read> NarReader<'_, R> {
    fn length(&mut self) -> io::Result<u64> {
        let mut bytes = [0u8; 8];
        self.inner.read_exact(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn padding(&mut self, len: u64) -> io::Result<()> {
        let padding = padding(len);
        let mut zeros = [0u8; 8];
        self.inner.read_exact(&mut zeros[..padding])?;
        if zeros[..padding].iter().any(|&b| b != 0) {
            return Err(invalid("a NAR string's padding isn't zero"));
        }
        Ok(())
    }

    /// a short string: a keyword, a name or a symlink's target.
    fn string(&mut self) -> io::Result<Vec<u8>> {
        let len = self.length()?;
        if len > NAME_MAX {
            return Err(invalid(format!("a NAR name of {len} bytes")));
        }
        let mut bytes = vec![0u8; len as usize];
        self.inner.read_exact(&mut bytes)?;
        self.padding(len)?;
        Ok(bytes)
    }

    fn expect(&mut self, word: &[u8]) -> io::Result<()> {
        let found = self.string()?;
        if found != word {
            return Err(invalid(format!(
                "the NAR has {:?} where {:?} goes",
                String::from_utf8_lossy(&found),
                String::from_utf8_lossy(word)
            )));
        }
        Ok(())
    }

    fn node(&mut self, path: &Path) -> io::Result<()> {
        self.expect(OPEN)?;
        self.expect(TYPE)?;
        let kind = self.string()?;
        if kind == REGULAR {
            let mut word = self.string()?;
            let executable = word == EXECUTABLE;
            if executable {
                self.expect(b"")?;
                word = self.string()?;
            }
            if word != CONTENTS {
                return Err(invalid("a regular file in the NAR has no contents"));
            }
            let len = self.length()?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(if executable { 0o755 } else { 0o644 })
                .open(path)?;
            let copied = io::copy(&mut self.inner.by_ref().take(len), &mut file)?;
            if copied != len {
                return Err(invalid("the NAR ends inside a file"));
            }
            self.padding(len)?;
        } else if kind == SYMLINK {
            self.expect(TARGET)?;
            let target = self.string()?;
            if !symlink_target_ok(&target) {
                return Err(invalid("a NAR symlink's target is empty or holds NUL"));
            }
            std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(&target), path)?;
        } else if kind == DIRECTORY {
            std::fs::create_dir(path)?;
            let mut last: Option<Vec<u8>> = None;
            loop {
                let word = self.string()?;
                if word == CLOSE {
                    return Ok(());
                }
                if word != ENTRY {
                    return Err(invalid(
                        "a NAR directory holds something other than entries",
                    ));
                }
                self.expect(OPEN)?;
                self.expect(NAME)?;
                let name = self.string()?;
                if !entry_name_ok(&name) {
                    return Err(invalid(format!(
                        "'{}' can't be a directory entry name",
                        String::from_utf8_lossy(&name)
                    )));
                }
                // entries come in byte order once each, so none can replace another.
                if last.as_ref().is_some_and(|last| *last >= name) {
                    return Err(invalid("a NAR directory's entries are out of order"));
                }
                self.expect(NODE)?;
                self.node(&path.join(std::ffi::OsStr::from_bytes(&name)))?;
                self.expect(CLOSE)?;
                last = Some(name);
            }
        } else {
            return Err(invalid(format!(
                "a NAR node of type {:?}",
                String::from_utf8_lossy(&kind)
            )));
        }
        self.expect(CLOSE)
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

    // a tree restored from its NAR dumps to the same NAR, executable bits and links included.
    #[test]
    fn a_restored_tree_dumps_to_the_nar_it_came_from() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        std::fs::create_dir_all(source.join("sub/empty")).unwrap();
        std::fs::write(source.join("a"), "seven b").unwrap();
        std::fs::write(source.join("sub/run"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(
            source.join("sub/run"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("../a", source.join("sub/link")).unwrap();
        let nar = dump(&source).unwrap();
        let restored = directory.path().join("restored");
        restore(&mut nar.as_slice(), &restored).unwrap();
        assert_eq!(dump(&restored).unwrap(), nar);
    }

    // a symlink the writer refuses to serialize, empty or holding NUL, is refused as data when a
    // NAR holds one, the same way a bad entry name is.
    #[test]
    fn a_nar_with_a_symlink_the_writer_refuses_is_refused_as_data() {
        let directory = tempfile::tempdir().unwrap();
        for target in [&b""[..], b"a\0b"] {
            let mut writer = NarWriter { out: Vec::new() };
            writer.string(MAGIC).unwrap();
            writer.string(OPEN).unwrap();
            writer.string(TYPE).unwrap();
            writer.string(SYMLINK).unwrap();
            writer.string(TARGET).unwrap();
            writer.string(target).unwrap();
            writer.string(CLOSE).unwrap();
            let error =
                restore(&mut writer.out.as_slice(), &directory.path().join("link")).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        }
    }

    // a NAR from a store is still bytes from elsewhere: an entry that names its way out of the
    // directory it's restored to, or a NAR cut short, is refused.
    #[test]
    fn a_nar_naming_its_way_out_or_cut_short_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let escape = NarNode::Directory(BTreeMap::from([(
            "x".to_owned(),
            NarNode::regular(false, b"x".to_vec()),
        )]))
        .to_nar()
        .unwrap()
        .bytes;
        // the entry's name is the only "x" before its contents; write ".." over it would change its
        // length, so the test builds the bytes by hand from a name of the same length.
        let mut writer = NarWriter { out: Vec::new() };
        writer.string(b"nix-archive-1").unwrap();
        writer.string(b"(").unwrap();
        writer.string(b"type").unwrap();
        writer.string(b"directory").unwrap();
        writer.string(b"entry").unwrap();
        writer.string(b"(").unwrap();
        writer.string(b"name").unwrap();
        writer.string(b"..").unwrap();
        writer.string(b"node").unwrap();
        writer
            .node(&NarNode::regular(false, b"x".to_vec()))
            .unwrap();
        writer.string(b")").unwrap();
        writer.string(b")").unwrap();
        assert!(restore(&mut writer.out.as_slice(), &directory.path().join("out")).is_err());
        let cut = &escape[..escape.len() - 16];
        assert!(restore(&mut &cut[..], &directory.path().join("cut")).is_err());
    }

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

    // a file set written from files elsewhere on disk, in any order, is the NAR of the directory
    // that would hold exactly those files at their places: what a source's address is computed
    // from without the directory ever being made.
    #[test]
    fn a_file_set_dumps_as_the_directory_holding_only_it() {
        let directory = tempfile::tempdir().unwrap();
        let (elsewhere, tree) = (directory.path().join("x"), directory.path().join("t"));
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(tree.join("a/b")).unwrap();
        for (name, contents) in [("one", "1"), ("two", "nine bytes")] {
            std::fs::write(elsewhere.join(name), contents).unwrap();
        }
        std::fs::write(tree.join("a/b/one"), "1").unwrap();
        std::fs::write(tree.join("a.rs"), "nine bytes").unwrap();
        std::fs::set_permissions(tree.join("a.rs"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::os::unix::fs::symlink("a.rs", tree.join("z")).unwrap();
        let mut streamed = Vec::new();
        dump_tree(
            [
                (
                    "z",
                    Leaf::Symlink {
                        target: b"a.rs".as_slice(),
                    },
                ),
                (
                    "a/b/one",
                    Leaf::File {
                        path: &elsewhere.join("one"),
                        executable: false,
                        digest: Some(Sha256::digest(b"1")),
                    },
                ),
                (
                    "a.rs",
                    Leaf::File {
                        path: &elsewhere.join("two"),
                        executable: true,
                        digest: None,
                    },
                ),
            ],
            &mut streamed,
        )
        .unwrap();
        assert_eq!(streamed, dump(&tree).unwrap());
    }

    // a file whose contents aren't what its caller hashed changed between the two reads, so the
    // NAR would describe neither; it's refused rather than hashed or sent.
    #[test]
    fn a_file_that_changed_since_it_was_hashed_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("a.rs");
        std::fs::write(&file, "now").unwrap();
        let leaf = Leaf::File {
            path: &file,
            executable: false,
            digest: Some(Sha256::digest(b"before")),
        };
        let error = dump_tree([("a.rs", leaf)], &mut Vec::new()).unwrap_err();
        assert!(
            error.to_string().contains("changed while it was read"),
            "{error}"
        );
    }

    #[test]
    fn a_file_set_that_cant_be_a_tree_is_refused() {
        let file = Leaf::Symlink {
            target: b"x".as_slice(),
        };
        let refused = |leaves: &[(&str, Leaf<'_>)]| {
            dump_tree(leaves.iter().copied(), &mut Vec::new()).is_err()
        };
        assert!(refused(&[("a", file), ("a", file)]));
        assert!(refused(&[("a", file), ("a/b", file)]));
        assert!(refused(&[("a/../b", file)]));
        assert!(refused(&[("a//b", file)]));
        assert!(refused(&[(
            "a",
            Leaf::Symlink {
                target: b"".as_slice()
            }
        )]));
        assert!(!refused(&[("a/b", file), ("a/c", file)]));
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
