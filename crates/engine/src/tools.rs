//! the store paths a plan's programs run from, held open for a build. a garbage collector takes a
//! path an open file is in as live, reading `/proc/<pid>/fd` on Linux, so none goes from under a
//! compile, and no daemon is asked to keep one.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;

use shikumi_derivation::{StoreDir, StorePath};

use crate::EngineError;

/// what [`crate::Plan::tools`] says of its programs.
#[derive(Debug, Clone, Copy)]
pub struct Tools<'a> {
    /// the paths the programs are in. whoever provides them keeps them in the store.
    pub paths: &'a [StorePath],
    /// what each path they reach refers to, which a build would otherwise ask the store.
    pub references: &'a BTreeMap<StorePath, BTreeSet<StorePath>>,
}

impl Default for Tools<'_> {
    fn default() -> Self {
        static NONE: BTreeMap<StorePath, BTreeSet<StorePath>> = BTreeMap::new();
        Self {
            paths: &[],
            references: &NONE,
        }
    }
}

/// the tools of a running build, open until it's dropped.
#[derive(Debug)]
pub(crate) struct Open {
    _paths: Vec<File>,
}

/// opens each of `paths`. one that isn't there fails the build by name, before it reuses anything:
/// a build with no tools can't run a unit, and one that found nothing to run would only hide it.
pub(crate) fn open(paths: &[StorePath], dir: &StoreDir) -> Result<Open, EngineError> {
    let open = paths
        .iter()
        .map(|path| {
            File::open(dir.display(path)).map_err(|source| match source.kind() {
                std::io::ErrorKind::NotFound => EngineError::ToolGone(dir.display(path)),
                _ => EngineError::Io {
                    path: dir.display(path).into(),
                    source,
                },
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(Open { _paths: open })
}
