//! the context cache's stat cache: `shikumi-stat`'s, deriving nothing from the files it hashes,
//! kept in the cache directory. an entry is kept for as long as Git tracks its file, whichever
//! command last saw it, so one that reads part of the keyed set leaves the rest for the next.
//!
//! an evaluation copies only regular files, so the registry sees a file as one or as absent: a
//! symlink is absent here, as a directory is, which is what `Seen` holds that the shared one
//! doesn't.

use std::io;
use std::path::{Path, PathBuf};

use shikumi_derivation::Sha256;
use shikumi_stat::Nothing;

pub(crate) use shikumi_stat::{nanos, used};

/// the entries a run hashed afresh, for [`StatCache::save`].
pub(crate) type Fresh = shikumi_stat::Fresh<()>;

/// a keyed file as the evaluation will see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Seen {
    /// a regular file, its digest, and whether it's executable, which its store copy keeps.
    File { digest: Sha256, executable: bool },
    /// not a regular file: missing, a symlink or a directory. none of them is copied.
    Absent,
}

/// a checkout's stat cache, loaded from its file in the cache directory.
#[derive(Debug)]
pub(crate) struct StatCache(shikumi_stat::StatCache<Nothing>);

impl StatCache {
    /// the cache at `path` for the checkout at `root`, in `boot`; one that's missing, unreadable,
    /// for another root or from another boot starts empty.
    pub(crate) fn load(path: PathBuf, root: &str, boot: &shikumi_stat::Boot) -> Self {
        Self(shikumi_stat::StatCache::load_in(path, root, boot))
    }

    /// how each of `files`, relative to `root`, is seen, in the order given, and the entries that
    /// changed.
    pub(crate) fn see(&self, root: &Path, files: &[String]) -> io::Result<(Vec<Seen>, Fresh)> {
        let (seen, fresh) = self.0.see(root, files, |_| Nothing)?;
        let seen = seen
            .into_iter()
            .map(|seen| match seen {
                shikumi_stat::Seen::File {
                    digest, executable, ..
                } => Seen::File { digest, executable },
                shikumi_stat::Seen::Symlink { .. } | shikumi_stat::Seen::Absent => Seen::Absent,
            })
            .collect();
        Ok((seen, fresh))
    }

    /// keeps the entry of every file `tracked` says Git still tracks, with the fresh ones in
    /// place, and writes the cache when anything changed.
    pub(crate) fn save(self, tracked: impl Fn(&str) -> bool, fresh: Fresh) {
        self.0.save(tracked, fresh);
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    fn digest(seen: &Seen) -> Sha256 {
        match seen {
            Seen::File { digest, .. } => *digest,
            Seen::Absent => panic!("a file the test wrote wasn't seen"),
        }
    }

    // a command that sees the whole keyed set hashes a project file, which is then rewritten at
    // the same size in the tick that run read it: its entry keeps the file's stat beside the old
    // digest, racy. a command that sees only part of the set, as `context` does, keeps the entry
    // for Git still tracks the file, and writes the cache for what it hashed. the next command
    // that reads the project file hashes it again rather than serving the old digest. a test
    // can't make a rewrite keep ctime, so it writes the racy entry into the cache itself.
    #[test]
    fn a_partial_view_s_save_never_makes_a_racy_entry_trusted() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = cache.path().join("stat.json");
        let all: Vec<String> = ["plan.nix", "project.nix"].map(str::to_owned).into();
        std::fs::write(root.path().join("plan.nix"), "{ }").unwrap();
        std::fs::write(root.path().join("project.nix"), "aaaa").unwrap();
        let named = cache.path().join("boot_id");
        std::fs::write(&named, "a-boot\n").unwrap();
        let boot = shikumi_stat::Boot::at(&named);
        let document = StatCache::load(path.clone(), "/root", &boot);
        let (_, fresh) = document.see(root.path(), &all).unwrap();
        document.save(|_| true, fresh);

        std::fs::write(root.path().join("project.nix"), "bbbb").unwrap();
        let rewritten = std::fs::symlink_metadata(root.path().join("project.nix")).unwrap();
        let mut written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let entry = &mut written["files"]["project.nix"];
        let mtime = nanos(rewritten.mtime(), rewritten.mtime_nsec());
        entry["stat"] = serde_json::json!({
            "size": rewritten.size(),
            "mtime": i64::try_from(mtime).unwrap(),
            "ctime": i64::try_from(nanos(rewritten.ctime(), rewritten.ctime_nsec())).unwrap(),
            "inode": rewritten.ino(),
            "device": rewritten.dev(),
            "mode": rewritten.mode(),
        });
        entry["hashed"] = serde_json::json!(i64::try_from(mtime).unwrap());
        std::fs::write(&path, serde_json::to_vec(&written).unwrap()).unwrap();

        // the plan changed too, so the partial view has something of its own to write, and the
        // partial view's run begins strictly after the rewrite, as a later command does.
        std::fs::write(root.path().join("plan.nix"), "{ a = 1; }").unwrap();
        shikumi_testing::after(&root.path().join("project.nix"), cache.path());
        let context = StatCache::load(path.clone(), "/root", &boot);
        let (_, fresh) = context.see(root.path(), &all[..1]).unwrap();
        assert_eq!(fresh.len(), 1);
        let tracked = |file: &str| all.iter().any(|kept| kept == file);
        context.save(tracked, fresh);

        let (seen, _) = StatCache::load(path, "/root", &boot)
            .see(root.path(), &all)
            .unwrap();
        assert_eq!(
            digest(&seen[1]),
            Sha256::digest(b"bbbb"),
            "the project file's stale digest was served after a partial view saved the cache"
        );
    }
}
