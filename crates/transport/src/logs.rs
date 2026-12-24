//! what the builders of one request's targets printed, collected line by line as the store says it,
//! whichever transport hears it. nothing else the request built is kept.

use std::collections::HashMap;

use crate::BuildLog;

/// each target's log by its `.drv`, as the store writes the path.
#[derive(Debug, Default)]
pub(crate) struct Logs {
    /// none until a builder of the target's starts.
    of: HashMap<String, Option<BuildLog>>,
    /// the target each of the store's running build activities is of.
    running: HashMap<u64, String>,
}

impl Logs {
    pub(crate) fn of(targets: impl IntoIterator<Item = String>) -> Self {
        Self {
            of: targets.into_iter().map(|target| (target, None)).collect(),
            running: HashMap::new(),
        }
    }

    /// a build activity `id` started for `derivation`. a target built twice in one request, as one
    /// whose output is checked, keeps its last build's log, which is the one its answer is of.
    pub(crate) fn started(&mut self, id: u64, derivation: String) {
        if let Some(log) = self.of.get_mut(&derivation) {
            *log = Some(BuildLog::default());
            self.running.insert(id, derivation);
        }
    }

    pub(crate) fn line(&mut self, id: u64, line: &str) {
        let of = self
            .running
            .get(&id)
            .and_then(|target| self.of.get_mut(target));
        if let Some(Some(log)) = of {
            log.push(line);
        }
    }

    /// what `derivation`'s builder printed. none where none started for this request.
    pub(crate) fn take(&mut self, derivation: &str) -> Option<BuildLog> {
        self.of.remove(derivation).flatten()
    }

    /// the first line of each log not taken yet.
    pub(crate) fn openings(&self) -> Box<[String]> {
        let logs = self.of.values().flatten();
        logs.filter_map(BuildLog::first)
            .map(str::to_owned)
            .collect()
    }
}
