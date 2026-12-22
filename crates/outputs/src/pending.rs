//! the generation a build names for its worktree's ingest owner to write, in a file beside the
//! generations, `pending`. docs/architecture/execution.md, under The generation, says who writes
//! it and when.
//!
//! every write of the file is whole, and none is synced. the records it names are the state
//! database's, which keeps its own commits. a file an unclean end of the system leaves torn reads
//! as a build that never said what it roots.

use std::io;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use shikumi_derivation::StorePath;

use crate::roots::{Generations, Rooted, list, listed, replace};

/// the file's name in the generations directory.
const PENDING: &str = "pending";
/// the line that starts the file, then the keep count the build was given.
const KEEP: &str = "keep ";
/// the lines that start the outputs' and the local paths' listings, once the build has said what
/// it roots. each is followed by a listing as the generations' local listings are.
const OUTPUTS: &str = "outputs";
const LOCAL: &str = "local";
/// the line that starts the sources the generation names that the store may lack, a line each: the
/// path, the tree it's laid out in and that tree's lock, tabs between.
const SOURCES: &str = "sources";
/// what a worktree's generations directory says is on its way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingGeneration {
    /// how many generations the worktree keeps, as the build that named this one was told.
    pub keep: NonZeroUsize,
    /// what the next generation roots, none where the file is torn, for which no generation is
    /// written.
    pub rooted: Option<Rooted>,
    /// the sources it names, for the owner to add those the store lacks.
    pub sources: Vec<NamedSource>,
}

/// a source a generation names, with where the worktree keeps its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedSource {
    pub path: StorePath,
    pub tree: PathBuf,
    /// the file whose shared lock keeps the tree.
    pub lock: PathBuf,
}

impl NamedSource {
    /// the source as a line of the file, if its paths can be one.
    fn line(&self) -> Option<String> {
        let (tree, lock) = (self.tree.to_str()?, self.lock.to_str()?);
        let one = |text: &str| !text.contains(['\t', '\n']);
        (one(tree) && one(lock)).then(|| format!("{}\t{tree}\t{lock}\n", self.path.base_name()))
    }

    fn of(line: &str) -> Option<Self> {
        let mut parts = line.split('\t');
        let source = Self {
            path: StorePath::from_base_name(parts.next()?).ok()?,
            tree: parts.next()?.into(),
            lock: parts.next()?.into(),
        };
        parts.next().is_none().then_some(source)
    }
}

impl Generations {
    /// says what the next generation roots, and which of it are `sources`, replacing the file
    /// whole.
    pub fn record_pending(&self, rooted: &Rooted, sources: &[NamedSource]) -> io::Result<()> {
        let mut text = format!("{KEEP}{}\n", self.keep());
        text.push_str(&format!("{OUTPUTS}\n{}", list(rooted.outputs())));
        text.push_str(&format!("{LOCAL}\n{}", list(rooted.local())));
        text.push_str(&format!("{SOURCES}\n"));
        // one whose tree no line can name is left for the store to have already.
        text.extend(sources.iter().filter_map(NamedSource::line));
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
            sources: Vec::new(),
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
    let at = |name: &str| rest.iter().position(|line| *line == name);
    let (outputs, local, sources) = (at(OUTPUTS)?, at(LOCAL)?, at(SOURCES)?);
    let outputs = rest.get(outputs + 1..local)?;
    let local = rest.get(local + 1..sources)?;
    Some(PendingGeneration {
        keep,
        rooted: Some(Rooted::listed(
            listed(outputs.iter().copied()).ok()?,
            listed(local.iter().copied()).ok()?,
        )),
        sources: rest[sources + 1..]
            .iter()
            .map(|line| NamedSource::of(line))
            .collect::<Option<_>>()?,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    // a directory says nothing is coming until a build says what it roots, and then says that until
    // the owner clears it. a set read back is the set written, outputs and local paths apart.
    #[test]
    fn a_pending_generation_reads_back_as_it_was_written() {
        let directory = tempfile::tempdir().unwrap();
        let keep = NonZeroUsize::new(3).unwrap();
        let generations = Generations::new(directory.path().join("roots"), keep);
        assert_eq!(generations.pending().unwrap(), None);
        assert!(!generations.has_pending());
        let rooted = Rooted::listed(
            BTreeSet::from([path("a"), path("b")]),
            BTreeSet::from([path("b")]),
        );
        let sources = vec![NamedSource {
            path: path("b"),
            tree: "/w/.shikumi/trees/b".into(),
            lock: "/w/.shikumi/trees.lock".into(),
        }];
        generations.record_pending(&rooted, &sources).unwrap();
        assert!(generations.has_pending());
        let named = PendingGeneration {
            keep,
            rooted: Some(rooted),
            sources,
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
        generations.record_pending(&rooted, &[]).unwrap();
        assert_eq!(
            generations.kept_local(),
            BTreeSet::from([path("local")]),
            "a just-made output named for the owner can be evicted"
        );
    }

    // a handover's writes of the pending file and the generations' lists are whole and never
    // synced, counted from every call they make.
    #[test]
    fn writing_what_s_pending_syncs_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let generations = Generations::new(directory.path().join("roots"), NonZeroUsize::MIN);
        let rooted = Rooted::in_store(BTreeSet::from([path("a")]));
        let ((), counts) = shikumi_sandbox::count::count(|| {
            generations.record_pending(&rooted, &[]).unwrap();
            generations.clear_pending().unwrap();
        })
        .unwrap();
        assert_eq!(counts.get(shikumi_sandbox::count::Operation::Fsync), 0);
    }

    // a pending file an unclean end left torn, empty or holding what no build writes, says paths
    // are on their way and nothing of what's rooted, rather than failing whoever reads it.
    #[test]
    fn a_torn_pending_file_names_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let keep = NonZeroUsize::new(2).unwrap();
        let generations = Generations::new(directory.path().join("roots"), keep);
        generations
            .record_pending(&Rooted::in_store(BTreeSet::from([path("a")])), &[])
            .unwrap();
        let file = directory.path().join("roots").join(PENDING);
        for torn in [&b""[..], &[0u8; 64][..], &b"keep 2\noutputs\n0mdq"[..]] {
            std::fs::write(&file, torn).unwrap();
            assert_eq!(
                generations.pending().unwrap(),
                Some(PendingGeneration {
                    keep,
                    rooted: None,
                    sources: Vec::new(),
                }),
                "{torn:?}"
            );
        }
    }
}
