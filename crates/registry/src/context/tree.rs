//! the NAR hash and size of a store copy, computed before the copy is made. the evaluation enters
//! each copy by its hash, the copying evaluation checks the copy against it, and an evaluation's
//! own store registers the copy with both. the NAR streams from disk into the hash through a
//! buffer, so neither a file nor the NAR is ever whole in memory.

use std::io;
use std::path::Path;

use shikumi_derivation::{Hashing, Sha256, dump_into};

/// a tree's NAR hash and the NAR's size in bytes, as a store registers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Nar {
    pub(crate) hash: Sha256,
    pub(crate) size: u64,
}

/// the NAR of everything under `directory`, symlinks as themselves.
pub(crate) fn directory(directory: &Path) -> io::Result<Nar> {
    let mut hashing = Hashing::new(io::sink());
    dump_into(directory, &mut hashing)?;
    let (hash, size, _) = hashing.finish();
    Ok(Nar { hash, size })
}

#[cfg(test)]
mod tests {
    use super::*;

    // the expected value is `nix-hash --type sha256 --sri` of this tree on Lix 2.95.4. the tree
    // holds a directory, a regular file, an executable and a symlink, the four things a NAR
    // distinguishes. a different value means the NAR hashed here isn't Nix's, so every copy would
    // be entered by a hash its store refuses.
    #[test]
    fn a_directory_hashes_as_nix_hashes_it() {
        let root = tempfile::tempdir().unwrap();
        let tree = root.path().join("t");
        std::fs::create_dir_all(tree.join("a")).unwrap();
        std::fs::write(tree.join("a/b.nix"), "1").unwrap();
        std::fs::write(tree.join("x.sh"), "2").unwrap();
        std::fs::set_permissions(
            tree.join("x.sh"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("a/b.nix", tree.join("link")).unwrap();
        let nar = directory(&tree).unwrap();
        assert_eq!(
            nar.hash.to_sri(),
            "sha256-u741gTHGMCAtq98jOB8rvwuphsRrz8Jx/Iy5LANiSYY="
        );
        assert_eq!(
            nar.size,
            shikumi_derivation::dump(&tree).unwrap().len() as u64
        );
    }

    // a keyed part's copy far larger than the buffer is hashed through it, so the process's peak
    // memory grows by nowhere near its size. the file is sparse, so writing it costs no disk.
    #[test]
    fn a_large_copy_is_hashed_without_being_held_in_memory() {
        const SIZE: u64 = 64 << 20;
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("t")).unwrap();
        std::fs::File::create(root.path().join("t/big.nix"))
            .unwrap()
            .set_len(SIZE)
            .unwrap();
        let before = shikumi_testing::peak_rss();
        let nar = directory(&root.path().join("t")).unwrap();
        let grown = shikumi_testing::peak_rss().saturating_sub(before);
        assert!(nar.size > SIZE);
        assert!(
            grown < SIZE / 8,
            "hashing a {SIZE}-byte copy raised the peak by {grown} bytes"
        );
    }
}
