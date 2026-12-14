//! a kept tree's record: each file's stat and digest, taken when the tree was kept, which says
//! later whether the tree is still what was kept. it's the stat cache's rule for trusting a file,
//! held as bytes for whoever stores the record, so the rule has one home: a stat that holds in
//! the boot that recorded it vouches for its file, and otherwise the digest decides.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;

use rayon::prelude::*;
use shikumi_contract::Spread;
use shikumi_derivation::Sha256;

use crate::{Clock, Counters, Entry, Nothing, Reader, Stat, Written, own_digest};

/// what a record calls the tree it's of, in place of a checkout's root: a kept tree is found by
/// whoever stores its record, never by the record.
const TREE: &str = "kept";

/// a tree as it was kept.
#[derive(Debug, Clone)]
pub struct Kept(Written<()>);

/// digests of files whose bytes were vouched for, by the file: its inode with the size and
/// modification time it had. a hard link shares all three, and a file made later in an inode
/// another file freed has a later time, so its bytes are never taken for the freed one's.
#[derive(Debug, Clone, Default)]
pub struct Known(HashMap<Identity, Sha256>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Identity {
    inode: u64,
    size: u64,
    mtime: i128,
}

impl Identity {
    fn of(stat: &Stat) -> Self {
        Self {
            inode: stat.inode,
            size: stat.size,
            mtime: stat.mtime,
        }
    }
}

impl Known {
    fn get(&self, stat: &Stat) -> Option<Sha256> {
        self.0.get(&Identity::of(stat)).copied()
    }
}

/// whether a tree is what its record says, each answer worse than the one before it, so a tree's is
/// its worst file's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Holds {
    /// every file's stat vouched for it.
    ByStats,
    /// every file is as recorded, and at least one needed its bytes hashed to say so: its stat
    /// moved, as a hard link made to it or removed from it moves its ctime, or the record is
    /// another boot's. a record taken again now would vouch by stats alone.
    ByBytes,
    /// a file was added, removed or changed, or couldn't be read.
    No,
}

/// what ends a check of a tree before every file is looked at.
enum Stop {
    /// a file doesn't hold.
    Changed,
    Failed(io::Error),
}

/// one listed file as a record takes it: its entry, with its hash's spread where it was hashed
/// here.
type Listed = (String, Entry<()>, Option<Spread>);

impl Kept {
    /// records `files`, the tree at `root` as its caller listed it with a stat of each, in the
    /// boot `boot`, begun once `clock` has passed the last change to any of them, so no stat is
    /// recorded in the tick its file changed in. every file has a digest: one `known` has is its,
    /// a file whose bytes were already vouched for, and every other is hashed here, on Rayon's
    /// pool. returns the record, the files it hashed and where their hashing went, its counters
    /// read as `counters` says. a symlink is known by its target, never by what it points at.
    pub fn record(
        root: &Path,
        files: &[(String, Stat)],
        (clock, boot): (&Clock, Option<String>),
        (known, counters): (&Known, Counters),
    ) -> io::Result<(Self, Vec<String>, Spread)> {
        let latest = files
            .iter()
            .map(|(_, stat)| stat.changed())
            .max()
            .unwrap_or(i128::MIN);
        let began = clock.after(latest).ok();
        let entries: Vec<io::Result<Listed>> = files
            .par_iter()
            .with_min_len(shikumi_parallel::least(shikumi_parallel::STAT))
            .map(|&(ref file, stat)| {
                let (digest, hashed) = match known.get(&stat) {
                    Some(digest) => (digest, None),
                    None => {
                        let (digest, spread) = own_digest(&root.join(file), &stat, counters)?;
                        (digest, Some(spread))
                    }
                };
                let entry = Entry {
                    stat,
                    digest: Some(digest),
                    derived: (),
                    hashed: began,
                };
                Ok((file.clone(), entry, hashed))
            })
            .collect();
        let mut recorded = HashMap::with_capacity(entries.len());
        let mut hashed = Vec::new();
        let mut times = Spread::ZERO;
        for entry in entries {
            let (file, entry, fresh) = entry?;
            if let Some(fresh) = fresh {
                hashed.push(file.clone());
                times += fresh;
            }
            recorded.insert(file, entry);
        }
        Ok((
            Self(Written {
                root: TREE.to_owned(),
                boot,
                reader: Nothing::IDENTITY.to_owned(),
                files: recorded,
            }),
            hashed,
            times,
        ))
    }

    /// the record `bytes` hold, as it's read in the boot `boot`; none where they aren't one.
    pub fn from_bytes(bytes: &[u8], boot: Option<String>) -> Option<Self> {
        let written: Written<()> = serde_json::from_slice(bytes).ok()?;
        (written.root == TREE && written.reader == Nothing::IDENTITY)
            .then(|| Self(written.in_boot(boot)))
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(&self.0).expect("a kept tree's record serializes")
    }

    /// whether `files`, relative to `root`, each with the stat its caller took of it, are exactly
    /// the files recorded, each as its entry says: by its stat where that vouches for it, and
    /// otherwise by its bytes against its digest, hashed on Rayon's pool. the first file that
    /// doesn't hold, or can't be read, ends the check, since the tree doesn't hold either way.
    pub fn holds(&self, root: &Path, files: &[(String, Stat)]) -> io::Result<Holds> {
        if files.len() != self.0.files.len() {
            return Ok(Holds::No);
        }
        files
            .par_iter()
            .with_min_len(shikumi_parallel::least(shikumi_parallel::STAT))
            .map(|(file, stat)| match self.holds_one(root, file, stat) {
                Ok(Holds::No) => Err(Stop::Changed),
                Ok(holds) => Ok(holds),
                Err(error) => Err(Stop::Failed(error)),
            })
            .try_reduce(|| Holds::ByStats, |all, one| Ok(all.max(one)))
            .or_else(|stop| match stop {
                Stop::Changed => Ok(Holds::No),
                Stop::Failed(error) => Err(error),
            })
    }

    fn holds_one(&self, root: &Path, file: &str, stat: &Stat) -> io::Result<Holds> {
        let Some(entry) = self.0.files.get(file) else {
            return Ok(Holds::No);
        };
        if entry.vouches(stat) {
            return Ok(Holds::ByStats);
        }
        let Some(digest) = entry.digest else {
            return Ok(Holds::No);
        };
        if stat.size != entry.stat.size || stat.link() != entry.stat.link() {
            return Ok(Holds::No);
        }
        match own_digest(&root.join(file), stat, Counters::Unread) {
            Ok((now, _)) if now == digest => Ok(Holds::ByBytes),
            Ok(_) => Ok(Holds::No),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Holds::No),
            Err(error) => Err(error),
        }
    }

    /// each recorded file's digest, by the file it was recorded of: what a tree that shares those
    /// files, such as a link of this one or a session that kept this one's work products, records
    /// without hashing them again.
    pub fn known(&self) -> Known {
        Known(
            self.0
                .files
                .values()
                .filter_map(|entry| Some((Identity::of(&entry.stat), entry.digest?)))
                .collect(),
        )
    }

    /// the recorded files' inodes.
    pub fn inodes(&self) -> HashSet<u64> {
        self.0
            .files
            .values()
            .map(|entry| entry.stat.inode())
            .collect()
    }

    /// the recorded files' names.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.files.keys().map(String::as_str)
    }

    /// how many files the record holds.
    pub fn len(&self) -> usize {
        self.0.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.files.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stated(root: &Path, files: &[&str]) -> Vec<(String, Stat)> {
        files
            .iter()
            .filter_map(|file| {
                let metadata = std::fs::symlink_metadata(root.join(file)).ok()?;
                Some(((*file).to_owned(), Stat::of(&metadata)))
            })
            .collect()
    }

    fn recorded(root: &Path, clocks: &Path, files: &[&str], boot: &str) -> (Kept, Vec<String>) {
        let clock = Clock::open(&clocks.join("clock")).unwrap();
        Kept::record(
            root,
            &stated(root, files),
            (&clock, Some(boot.to_owned())),
            (&Known::default(), Counters::Unread),
        )
        .map(|(kept, hashed, _)| (kept, hashed))
        .unwrap()
    }

    // a hash reads its thread's counters only where its caller asks, and a record of files whose
    // counters weren't read has none to sum, while its times and bytes are summed either way.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_record_reads_its_hashes_counters_only_when_asked() {
        let (root, clocks) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(root.path().join("a"), "abc").unwrap();
        std::fs::write(root.path().join("b"), "de").unwrap();
        let clock = Clock::open(&clocks.path().join("clock")).unwrap();
        let spread = |counters| {
            Kept::record(
                root.path(),
                &stated(root.path(), &["a", "b"]),
                (&clock, Some("one".to_owned())),
                (&Known::default(), counters),
            )
            .unwrap()
            .2
        };
        let (unread, read) = (spread(Counters::Unread), spread(Counters::Read));
        assert_eq!((unread.items, unread.bytes), (2, 5));
        assert_eq!((unread.on_cpu_ns, unread.run_delay_ns), (None, None));
        assert_eq!((read.items, read.bytes), (2, 5));
        assert!(read.on_cpu_ns.is_some() && read.run_delay_ns.is_some());
    }

    fn holds(kept: &Kept, root: &Path, files: &[&str]) -> Holds {
        kept.holds(root, &stated(root, files)).unwrap()
    }

    // a kept tree holds by its stats until a file is added, removed or written, each a miss.
    #[test]
    fn a_kept_tree_holds_until_a_file_is_changed_added_or_removed() {
        let (root, clocks) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(root.path().join("a"), "a").unwrap();
        std::fs::write(root.path().join("b"), "b").unwrap();
        let (kept, hashed) = recorded(root.path(), clocks.path(), &["a", "b"], "one");
        assert_eq!(hashed.len(), 2, "a file with no known digest went unhashed");
        let kept = Kept::from_bytes(&kept.to_bytes(), Some("one".to_owned())).unwrap();
        assert_eq!(holds(&kept, root.path(), &["a", "b"]), Holds::ByStats);
        std::fs::write(root.path().join("c"), "c").unwrap();
        assert_eq!(holds(&kept, root.path(), &["a", "b", "c"]), Holds::No);
        std::fs::remove_file(root.path().join("c")).unwrap();
        std::fs::remove_file(root.path().join("b")).unwrap();
        assert_eq!(holds(&kept, root.path(), &["a"]), Holds::No);
        std::fs::write(root.path().join("b"), "x").unwrap();
        assert_eq!(holds(&kept, root.path(), &["a", "b"]), Holds::No);
    }

    // a link made to a kept file moves its ctime, so its stat no longer vouches for it; its bytes
    // still hold, and a record taken again with the digests it had hashes nothing.
    #[test]
    fn a_file_whose_stat_moved_holds_by_its_bytes() {
        let (root, clocks) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(root.path().join("a"), "a").unwrap();
        let (kept, _) = recorded(root.path(), clocks.path(), &["a"], "one");
        std::fs::hard_link(root.path().join("a"), clocks.path().join("linked")).unwrap();
        assert_eq!(holds(&kept, root.path(), &["a"]), Holds::ByBytes);
        let clock = Clock::open(&clocks.path().join("clock")).unwrap();
        let (again, hashed, _) = Kept::record(
            root.path(),
            &stated(root.path(), &["a"]),
            (&clock, Some("one".to_owned())),
            (&kept.known(), Counters::Unread),
        )
        .unwrap();
        assert!(hashed.is_empty(), "a file of a known inode was hashed");
        assert_eq!(holds(&again, root.path(), &["a"]), Holds::ByStats);
    }

    // another boot's record vouches for nothing by stats: a file torn by an unclean end keeps its
    // stat, so only its bytes tell, and a whole one holds by them.
    #[test]
    fn another_boot_s_record_holds_only_by_its_bytes() {
        let (root, clocks) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(root.path().join("a"), "aaaa").unwrap();
        let (kept, _) = recorded(root.path(), clocks.path(), &["a"], "one");
        let bytes = kept.to_bytes();
        let after = Kept::from_bytes(&bytes, Some("two".to_owned())).unwrap();
        assert_eq!(holds(&after, root.path(), &["a"]), Holds::ByBytes);
        let mut torn: Written<()> = serde_json::from_slice(&bytes).unwrap();
        torn.files.get_mut("a").unwrap().digest = Some(Sha256::digest(b"aaab"));
        let torn = Kept::from_bytes(&serde_json::to_vec(&torn).unwrap(), Some("two".to_owned()));
        assert_eq!(holds(&torn.unwrap(), root.path(), &["a"]), Holds::No);
        let unknown = Kept::from_bytes(&bytes, None).unwrap();
        assert_eq!(holds(&unknown, root.path(), &["a"]), Holds::ByBytes);
    }

    // a link recorded is known by its target, as the tree holds it: the file it points at is
    // outside what was recorded, so writing that file isn't a change, and pointing it elsewhere
    // is.
    #[test]
    fn a_kept_link_is_known_by_its_target_not_what_it_points_at() {
        let (root, clocks) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(root.path().join("t"), "one").unwrap();
        std::os::unix::fs::symlink("t", root.path().join("l")).unwrap();
        let (kept, _) = recorded(root.path(), clocks.path(), &["l"], "one");
        std::fs::write(root.path().join("t"), "two").unwrap();
        assert_ne!(holds(&kept, root.path(), &["l"]), Holds::No);
        std::fs::remove_file(root.path().join("l")).unwrap();
        std::os::unix::fs::symlink("u", root.path().join("l")).unwrap();
        assert_eq!(holds(&kept, root.path(), &["l"]), Holds::No);
    }
}
