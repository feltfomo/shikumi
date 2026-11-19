//! the one shape for work a worker does beside a lock's sharers. work a sharer may see half made
//! runs a chunk at a time, each with the lock held whole and let go after it, a removal's chunk
//! giving way before each of its steps to a sharer that waits. work that may not run beside a
//! sharer at all holds no lock: a look before each of its steps finds whether one is in, and the
//! work stops at the first that does, leaving the rest to a later worker. who works in which
//! lane, and what a sharer waits for, is in docs/explanation/architecture.md, under the ingest
//! owner and The memory root. [`shikumi_state::turns`] is what keeps a sharer from waiting past
//! the chunk in progress, and how a look reads the lock.

use std::io;
use std::path::Path;
use std::time::Duration;

use shikumi_state::turns::{Look, Turns, Whole};

/// the most entries a chunk acts on: what bounds a chunk of small files.
pub(crate) const CHUNK_ENTRIES: usize = 512;

/// a lock its worker takes a chunk at a time.
#[derive(Debug, Clone)]
pub(crate) struct Lane {
    turns: Turns,
}

/// why a worker's work in a lane ended before it was done, leaving the rest to a later worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// a look before a step found a sharer in the lane or waiting for it.
    Shared,
    /// the lane's sharers left no gap to hold it whole in within the chunk's patience.
    NoGap,
}

/// what ended a worker's work in a lane early: a stop, which fails nothing, or a failure.
#[derive(Debug)]
pub(crate) enum Halt {
    Stopped(Stop),
    Failed(io::Error),
}

impl From<io::Error> for Halt {
    fn from(error: io::Error) -> Self {
        Self::Failed(error)
    }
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
    /// `patience`; stops, `work` not run, past that.
    pub(crate) fn chunk_within<R>(
        &self,
        patience: Duration,
        work: impl FnOnce() -> io::Result<R>,
    ) -> Result<R, Halt> {
        let Some(_chunk) = self.turns.whole_within(patience)? else {
            return Err(Halt::Stopped(Stop::NoGap));
        };
        Ok(work()?)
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

    /// the lane's look, for work that runs only while no sharer is in it.
    pub(crate) fn quiet(&self) -> io::Result<Quiet> {
        self.turns.look().map(Quiet)
    }
}

/// a lane looked at before each step of work that may not run beside its sharers: a sharer that
/// comes meets the step in progress at most, and the work stops at the next look.
#[derive(Debug)]
pub(crate) struct Quiet(Look);

impl Quiet {
    fn look(&self) -> Result<(), Halt> {
        if self.0.idle()? {
            return Ok(());
        }
        Err(Halt::Stopped(Stop::Shared))
    }

    /// runs `work` as one step, if no sharer is in the lane.
    pub(crate) fn step<R>(&self, work: impl FnOnce() -> io::Result<R>) -> Result<R, Halt> {
        self.look()?;
        Ok(work()?)
    }

    /// `items`, each taken from them as one step: the item after a look finds a sharer is the
    /// stop instead.
    pub(crate) fn steps<I: Iterator>(&self, items: I) -> Steps<'_, I> {
        Steps { quiet: self, items }
    }

    /// removes the tree at `tree` a step at a time, `each` called before each step.
    pub(crate) fn remove(&self, tree: &Path, mut each: impl FnMut()) -> Result<(), Halt> {
        let mut removal = shikumi_tree::Removal::new(tree);
        loop {
            self.look()?;
            each();
            if removal.step()? {
                return Ok(());
            }
        }
    }
}

/// [`Quiet::steps`].
#[derive(Debug)]
pub(crate) struct Steps<'a, I> {
    quiet: &'a Quiet,
    items: I,
}

impl<I: Iterator> Iterator for Steps<'_, I> {
    type Item = Result<I::Item, Halt>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Err(halt) = self.quiet.look() {
            return Some(Err(halt));
        }
        self.items.next().map(Ok)
    }
}
