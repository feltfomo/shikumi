//! finding which store paths a build output refers to, the way every Nix implementation does
//! (`scanForReferences` in CppNix 2.35.3 `src/libstore/references.cc`): a path is referred to when
//! its hash part appears anywhere in the output's NAR.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write};

use crate::{HASH_PART_LEN, StorePath, base32};

/// the paths among `candidates` whose hash part appears in `bytes`.
pub fn scan_references<'a>(
    bytes: &[u8],
    candidates: impl IntoIterator<Item = &'a StorePath>,
) -> BTreeSet<StorePath> {
    let mut scanner = ReferenceScanner::new(candidates);
    scanner.scan(bytes);
    scanner.finish()
}

/// [`scan_references`] over bytes written a piece at a time, as a NAR streams through on its way
/// elsewhere, so the output never has to be whole in memory: a hash part split across two writes is
/// found as it would be in one slice.
#[derive(Debug)]
pub struct ReferenceScanner<'a> {
    wanted: HashMap<&'a [u8], &'a StorePath>,
    /// the last bytes written, fewer than a hash part, which a later write may complete one with.
    carry: Vec<u8>,
    found: BTreeSet<StorePath>,
}

impl<'a> ReferenceScanner<'a> {
    pub fn new(candidates: impl IntoIterator<Item = &'a StorePath>) -> Self {
        Self {
            wanted: candidates
                .into_iter()
                .map(|path| (path.hash_part().as_bytes(), path))
                .collect(),
            carry: Vec::with_capacity(2 * HASH_PART_LEN),
            found: BTreeSet::new(),
        }
    }

    /// the candidates found in everything written.
    pub fn finish(self) -> BTreeSet<StorePath> {
        self.found
    }

    fn scan(&mut self, bytes: &[u8]) {
        // a hash part that starts in the carry ends in the first bytes of this write.
        let head = bytes.len().min(HASH_PART_LEN - 1);
        self.carry.extend_from_slice(&bytes[..head]);
        let boundary = std::mem::take(&mut self.carry);
        self.windows(&boundary);
        self.carry = boundary;
        self.windows(bytes);
        // what the next write may complete: the last bytes of everything so far.
        let keep = HASH_PART_LEN - 1;
        if bytes.len() >= keep {
            self.carry.clear();
            self.carry.extend_from_slice(&bytes[bytes.len() - keep..]);
        } else {
            let drop = self.carry.len().saturating_sub(keep);
            self.carry.drain(..drop);
        }
    }

    /// every hash part wholly inside `bytes`. a hash part is 32 digits of Nix's base-32 alphabet,
    /// so a window whose last non-digit is at `bad` can't hold one starting at or before it, and the
    /// scan skips past it: most bytes are looked at once.
    fn windows(&mut self, bytes: &[u8]) {
        let mut at = 0;
        while at + HASH_PART_LEN <= bytes.len() {
            let window = &bytes[at..at + HASH_PART_LEN];
            match window.iter().rposition(|&b| !base32::is_digit(b)) {
                Some(bad) => at += bad + 1,
                None => {
                    if let Some(path) = self.wanted.get(window) {
                        self.found.insert((*path).clone());
                    }
                    at += 1;
                }
            }
        }
    }
}

impl Write for ReferenceScanner<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.scan(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(hash: &str, name: &str) -> StorePath {
        StorePath::from_base_name(&format!("{hash}-{name}")).unwrap()
    }

    #[test]
    fn a_reference_is_found_wherever_its_hash_part_is() {
        let a = path("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr", "a");
        let b = path("1mdqa9w1p6cmli6976v4wi0sw9r4p5pr", "b");
        let c = path("2mdqa9w1p6cmli6976v4wi0sw9r4p5pr", "c");
        // `c`'s hash part right after a NUL and a non-digit, and at the very end.
        let bytes = format!("x/nix/store/{}-a/lib\0{}", a.hash_part(), c.hash_part());
        let found = scan_references(bytes.as_bytes(), [&a, &b, &c]);
        assert_eq!(found, BTreeSet::from([a, c]));
        assert!(scan_references(b"short", [&b]).is_empty());
    }

    // a NAR streams through the scanner in whatever pieces its writer makes, so a hash part may be
    // split at any byte, across several writes, some shorter than a hash part: every split has to
    // find what one slice finds.
    #[test]
    fn a_hash_part_split_across_writes_is_found_as_in_one_slice() {
        let a = path("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr", "a");
        let b = path("1mdqa9w1p6cmli6976v4wi0sw9r4p5pr", "b");
        let bytes = format!("x{}-a\0yy{}", a.hash_part(), b.hash_part());
        let whole = scan_references(bytes.as_bytes(), [&a, &b]);
        assert_eq!(whole, BTreeSet::from([a.clone(), b.clone()]));
        for first in 0..bytes.len() {
            for second in first..bytes.len() {
                let mut scanner = ReferenceScanner::new([&a, &b]);
                let raw = bytes.as_bytes();
                for piece in [&raw[..first], &raw[first..second], &raw[second..]] {
                    scanner.write_all(piece).unwrap();
                }
                assert_eq!(scanner.finish(), whole, "split at {first} and {second}");
            }
        }
        // three bytes at a time, so no write holds a whole hash part.
        let mut scanner = ReferenceScanner::new([&a, &b]);
        for piece in bytes.as_bytes().chunks(3) {
            scanner.write_all(piece).unwrap();
        }
        assert_eq!(scanner.finish(), whole);
    }
}
