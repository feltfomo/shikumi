//! the one shape for work a worker does beside a lock's sharers: a chunk at a time, each with the
//! lock held whole and let go after it, a removal's chunk giving way before each of its steps to a
//! sharer that waits. who works in which lane, and what a sharer waits for, is in
//! docs/explanation/architecture.md, under the ingest owner and The memory root.
//! [`shikumi_state::turns`] is what keeps a sharer from waiting past the chunk in progress.

use std::io;
use std::path::Path;
use std::time::Duration;

use shikumi_state::turns::{Turns, Whole};

/// the most entries a chunk acts on: what bounds a chunk of small files.
pub(crate) const CHUNK_ENTRIES: usize = 512;

/// a lock its worker takes a chunk at a time.
#[derive(Debug, Clone)]
pub(crate) struct Lane {
    turns: Turns,
}

impl Lane {
    pub(crate) fn new(turns: Turns) -> Self {
        Self { turns }
    }

    /// the lane, held for one chunk until it's dropped, once no sharer holds it or waits for it.
    /// it blocks.
    pub(crate) fn hold(&self) -> io::Result<Whole> {
        self.turns.whole()
    }

    /// runs `work` as one chunk if no sharer holds the lane or waits for it at some look within
    /// `patience`; none past that, `work` not run.
    pub(crate) fn chunk_within<R>(
        &self,
        patience: Duration,
        work: impl FnOnce() -> io::Result<R>,
    ) -> io::Result<Option<R>> {
        let Some(_chunk) = self.turns.whole_within(patience)? else {
            return Ok(None);
        };
        work().map(Some)
    }

    /// removes the tree at `dir` at most [`CHUNK_ENTRIES`] entries a chunk, each chunk going on
    /// where the last stopped, and stopping early, before its next step, for a waiting sharer.
    pub(crate) fn remove(&self, dir: &Path) -> io::Result<()> {
        let mut removal = shikumi_tree::Removal::new(dir);
        loop {
            let chunk = self.hold()?;
            let mut gone = false;
            for _ in 0..CHUNK_ENTRIES {
                if chunk.wanted()? {
                    break;
                }
                gone = removal.step()?;
                if gone {
                    break;
                }
            }
            drop(chunk);
            if gone {
                return Ok(());
            }
        }
    }
}
