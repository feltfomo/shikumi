//! the generation a build names for its worktree's ingest owner to write, in a file beside the
//! generations, `pending`; who writes it, and when, is in docs/architecture/execution.md,
//! under The generation. every write of it is whole, and none is synced: the records it names are
//! the state database's, which keeps its own commits, and a file an unclean end of the system
//! leaves torn is read as a build that never said what it roots.
//!
//! the file says the keep count the build was given, then, once the build has said what it roots,
//! `outputs` and `local`, each followed by a listing as the generations' local listings are. a
//! file from before the cache has no `local` listing, and nothing in it was local.

use std::io;
use std::num::NonZeroUsize;

use crate::roots::{Generations, Rooted, list, listed, replace};

/// the file's name in the generations directory.
const PENDING: &str = "pending";
/// the line that starts the file, then the keep count.
const KEEP: &str = "keep ";
/// the lines that start the outputs' and the local paths' listings.
const OUTPUTS: &str = "outputs";
const LOCAL: &str = "local";
/// the line an older version started a listing of its warm state's snapshots with, between the
/// two: no generation roots a snapshot any more, so that listing reads as nothing.
const RETIRED_SNAPSHOTS: &str = "snapshots";

/// what a worktree's generations directory says is on its way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingGeneration {
    /// how many generations the worktree keeps, as the build that named this one was told.
    pub keep: NonZeroUsize,
    /// what the next generation roots once every pending path has landed; none where a build
    /// began recording paths and died before it said, whose paths are added and no generation
    /// written for them.
    pub rooted: Option<Rooted>,
}

impl Generations {
    /// says, before a build records any path pending, that the worktree has paths on their way,
    /// so one that dies after recording a path leaves it found. it changes nothing a build already
    /// said it roots.
    pub fn begin_pending(&self) -> io::Result<()> {
        if self.has_pending() {
            return Ok(());
        }
        self.write_pending(&PendingGeneration {
            keep: self.keep(),
            rooted: None,
        })
    }

    /// says what the next generation roots once the pending paths have landed, replacing the file
    /// whole.
    pub fn record_pending(&self, rooted: &Rooted) -> io::Result<()> {
        self.write_pending(&PendingGeneration {
            keep: self.keep(),
            rooted: Some(rooted.clone()),
        })
    }

    /// forgets what an earlier build said the next generation roots, once a later build wrote
    /// its own, and still says paths are on their way.
    pub fn supersede_pending(&self) -> io::Result<()> {
        self.write_pending(&PendingGeneration {
            keep: self.keep(),
            rooted: None,
        })
    }

    fn write_pending(&self, pending: &PendingGeneration) -> io::Result<()> {
        let mut text = format!("{KEEP}{}\n", pending.keep);
        if let Some(rooted) = &pending.rooted {
            text.push_str(&format!("{OUTPUTS}\n{}", list(rooted.outputs())));
            text.push_str(&format!("{LOCAL}\n{}", list(rooted.local())));
        }
        std::fs::create_dir_all(self.dir())?;
        replace(&self.dir().join(PENDING), text.as_bytes()).map_err(io::Error::other)
    }

    /// whether the worktree has paths on their way: one stat.
    pub fn has_pending(&self) -> bool {
        self.dir().join(PENDING).exists()
    }

    /// what the directory says is on its way, if anything. a file that doesn't read as one a
    /// build wrote says paths are on their way and nothing of what's rooted, with this
    /// directory's keep count.
    pub fn pending(&self) -> io::Result<Option<PendingGeneration>> {
        let path = self.dir().join(PENDING);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(parse(&bytes).unwrap_or(PendingGeneration {
            keep: self.keep(),
            rooted: None,
        })))
    }

    /// says nothing is on its way any more, once what was is in the store and rooted.
    pub fn clear_pending(&self) -> io::Result<()> {
        match std::fs::remove_file(self.dir().join(PENDING)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

/// the pending generation a file's `bytes` say, if they're what a build wrote.
fn parse(bytes: &[u8]) -> Option<PendingGeneration> {
    let mut lines = std::str::from_utf8(bytes).ok()?.lines();
    let keep = lines.next()?.strip_prefix(KEEP)?.parse().ok()?;
    let rest: Vec<&str> = lines.collect();
    let rooted = match rest.as_slice() {
        [] => None,
        [OUTPUTS, rest @ ..] => {
            let (listing, local) = match rest.iter().position(|line| *line == LOCAL) {
                Some(at) => (&rest[..at], &rest[at + 1..]),
                None => (rest, &[][..]),
            };
            let outputs = match listing.iter().position(|line| *line == RETIRED_SNAPSHOTS) {
                Some(at) => &listing[..at],
                None => listing,
            };
            Some(Rooted::listed(
                listed(outputs.iter().copied()).ok()?,
                listed(local.iter().copied()).ok()?,
            ))
        }
        _ => return None,
    };
    Some(PendingGeneration { keep, rooted })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use shikumi_derivation::StorePath;

    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    // a directory says nothing is coming until a build begins recording paths pending, then that
    // something is, with its keep count and no set, then what the build roots, until the owner
    // clears it; a set read back is the set written, outputs and local paths apart.
    #[test]
    fn a_pending_generation_reads_back_as_each_step_left_it() {
        let directory = tempfile::tempdir().unwrap();
        let keep = NonZeroUsize::new(3).unwrap();
        let generations = Generations::new(directory.path().join("roots"), keep);
        assert_eq!(generations.pending().unwrap(), None);
        assert!(!generations.has_pending());
        generations.begin_pending().unwrap();
        assert!(generations.has_pending());
        let begun = PendingGeneration { keep, rooted: None };
        assert_eq!(generations.pending().unwrap(), Some(begun));
        let rooted = Rooted::listed(
            BTreeSet::from([path("a"), path("b")]),
            BTreeSet::from([path("b")]),
        );
        generations.record_pending(&rooted).unwrap();
        // a later begin changes nothing the build said.
        generations.begin_pending().unwrap();
        let named = PendingGeneration {
            keep,
            rooted: Some(rooted),
        };
        assert_eq!(generations.pending().unwrap(), Some(named));
        generations.clear_pending().unwrap();
        assert_eq!(generations.pending().unwrap(), None);
        generations.clear_pending().unwrap();
    }

    // the local outputs of a set a build named for its owner are kept from eviction as a written
    // generation's are, so a build's just-made outputs are safe before its owner writes them.
    #[test]
    fn a_set_named_for_the_owner_keeps_its_local_outputs() {
        let directory = tempfile::tempdir().unwrap();
        let generations = Generations::new(directory.path().join("roots"), NonZeroUsize::MIN);
        let rooted = Rooted::listed(
            BTreeSet::from([path("stored"), path("local")]),
            BTreeSet::from([path("local")]),
        );
        generations.record_pending(&rooted).unwrap();
        assert_eq!(
            generations.kept_local(),
            BTreeSet::from([path("local")]),
            "a just-made output named for the owner can be evicted"
        );
    }

    // a set an older version named listed its warm state's snapshots between its outputs and its
    // local paths, a snapshot among the local ones: it reads back as its outputs and their local
    // paths alone, so an older worktree's owner roots no snapshot.
    #[test]
    fn an_older_set_s_snapshots_read_as_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let generations = Generations::new(directory.path().join("roots"), NonZeroUsize::MIN);
        std::fs::create_dir_all(generations.dir()).unwrap();
        let (out, local, snapshot) = (path("out"), path("local"), path("out-session"));
        let older = format!(
            "keep 1\noutputs\n{out}\n{local}\nsnapshots\n{snapshot}\nlocal\n{local}\n{snapshot}\n",
            out = out.base_name(),
            local = local.base_name(),
            snapshot = snapshot.base_name(),
        );
        std::fs::write(generations.dir().join(PENDING), older).unwrap();
        let read = generations.pending().unwrap().unwrap().rooted.unwrap();
        assert_eq!(read.outputs(), &BTreeSet::from([out, local.clone()]));
        assert_eq!(read.local(), &BTreeSet::from([local]));
    }

    // a handover's writes of the pending file and the generations' lists are whole and never
    // synced, counted from every call they make.
    #[test]
    fn writing_what_s_pending_syncs_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let generations = Generations::new(directory.path().join("roots"), NonZeroUsize::MIN);
        let rooted = Rooted::in_store(BTreeSet::from([path("a")]));
        let ((), counts) = shikumi_sandbox::count::count(|| {
            generations.begin_pending().unwrap();
            generations.record_pending(&rooted).unwrap();
            generations.supersede_pending().unwrap();
            generations.clear_pending().unwrap();
        })
        .unwrap();
        assert_eq!(counts.get(shikumi_sandbox::count::Operation::Fsync), 0);
    }

    // a pending file an unclean end left torn, empty or holding what no build writes, says paths
    // are on their way and nothing of what's rooted, rather than failing whoever reads it.
    #[test]
    fn a_torn_pending_file_reads_as_begun_and_unnamed() {
        let directory = tempfile::tempdir().unwrap();
        let keep = NonZeroUsize::new(2).unwrap();
        let generations = Generations::new(directory.path().join("roots"), keep);
        generations
            .record_pending(&Rooted::in_store(BTreeSet::from([path("a")])))
            .unwrap();
        let file = directory.path().join("roots").join(PENDING);
        for torn in [&b""[..], &[0u8; 64][..], &b"keep 2\noutputs\n0mdq"[..]] {
            std::fs::write(&file, torn).unwrap();
            assert_eq!(
                generations.pending().unwrap(),
                Some(PendingGeneration { keep, rooted: None }),
                "{torn:?}"
            );
        }
    }
}
