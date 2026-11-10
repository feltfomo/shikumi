//! finding which store paths a build output refers to, the way every Nix implementation does
//! (`scanForReferences` in CppNix 2.35.3 `src/libstore/references.cc`): a path is referred to when
//! its hash part appears anywhere in the output's NAR.

use std::collections::{BTreeSet, HashMap};

use crate::{HASH_PART_LEN, StorePath, base32};

/// the paths among `candidates` whose hash part appears in `bytes`. a hash part is 32 digits of
/// Nix's base-32 alphabet, so a window whose last non-digit is at `bad` can't hold one starting at
/// or before it, and the scan skips past it: most bytes of an output are looked at once.
pub fn scan_references<'a>(
    bytes: &[u8],
    candidates: impl IntoIterator<Item = &'a StorePath>,
) -> BTreeSet<StorePath> {
    let wanted: HashMap<&[u8], &StorePath> = candidates
        .into_iter()
        .map(|path| (path.hash_part().as_bytes(), path))
        .collect();
    let mut found = BTreeSet::new();
    let mut at = 0;
    while at + HASH_PART_LEN <= bytes.len() {
        let window = &bytes[at..at + HASH_PART_LEN];
        match window.iter().rposition(|&b| !base32::is_digit(b)) {
            Some(bad) => at += bad + 1,
            None => {
                if let Some(path) = wanted.get(window) {
                    found.insert((*path).clone());
                }
                at += 1;
            }
        }
    }
    found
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
}
