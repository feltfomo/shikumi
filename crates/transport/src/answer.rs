//! what a store gives back for a target it was asked to build: its output paths, what was done for
//! this request, and what the builder printed.

use std::collections::BTreeMap;

use shikumi_derivation::{OutputName, StorePath};

shikumi_closed::closed_set! {
    /// what a store did for a target of one request.
    pub enum Did (as_str: &'static str) {
        /// it ran the target's builder for this request.
        Built => { as_str: "built" },
        /// it fetched the outputs from a substituter.
        Substituted => { as_str: "substituted" },
        /// every output was valid already, so nothing ran.
        Had => { as_str: "had" },
    }
}

/// a target's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub outputs: BTreeMap<OutputName, StorePath>,
    pub did: Did,
    /// what the target's builder printed. empty where none ran.
    pub log: BuildLog,
}

/// a target's answer from a check build, which runs its builder again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    /// whether the bytes are the ones the valid outputs hold.
    pub same: bool,
    pub log: BuildLog,
}

/// the most bytes of a target's log that are kept. what's kept is held in memory until its unit is
/// done, and a build runs a builder on every core. rustc's warnings for a large crate come to tens
/// of kilobytes, so past this a log is a program's own output, not something to read.
pub const LOG_BYTES: usize = 1 << 20;

/// what one builder printed, both its streams in the order the daemon read them. it's kept from
/// the first line, up to [`LOG_BYTES`], since the first line is what a build says of itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildLog {
    /// each line with its newline.
    text: String,
    dropped: usize,
}

impl BuildLog {
    /// appends a line. once one doesn't fit no later one is kept, so what's kept has no gap.
    pub(crate) fn push(&mut self, line: &str) {
        let line = line.trim_end_matches(['\r', '\n']);
        if self.dropped > 0 || self.text.len() + line.len() + 1 > LOG_BYTES {
            self.dropped += 1;
            return;
        }
        self.text.push_str(line);
        self.text.push('\n');
    }

    /// the lines kept, each ending in a newline.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// the builder's first line, without its newline. none where it printed nothing, or where the
    /// first line alone was too long to keep.
    pub fn first(&self) -> Option<&str> {
        self.text.lines().next()
    }

    /// how many lines were left out for want of room.
    pub fn dropped(&self) -> usize {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a log is kept from its first line to its bound, whole lines only and with no gap, and says
    // how many lines went.
    #[test]
    fn a_log_past_its_bound_keeps_its_head_and_counts_the_rest() {
        let mut log = BuildLog::default();
        assert_eq!(log.first(), None);
        log.push("the first\n");
        let half = "x".repeat(LOG_BYTES / 2);
        log.push(&half);
        assert_eq!(log.dropped(), 0);
        log.push(&half);
        log.push("short enough to fit");
        assert_eq!(log.dropped(), 2);
        assert_eq!(log.first(), Some("the first"));
        assert_eq!(log.text().lines().count(), 2);
        assert!(log.text().len() <= LOG_BYTES);
    }
}
