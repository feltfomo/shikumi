//! the store paths a plan's programs run from, held open for a build. a garbage collector takes a
//! path an open file is in as live, so none goes from under a compile, and no daemon is asked to
//! keep one. the conformance harness's `open-tool` case holds each Nix to that.

use std::collections::{BTreeMap, BTreeSet, HashMap};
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
        .map(|path| one(path, dir)?.ok_or_else(|| EngineError::ToolGone(dir.display(path))))
        .collect::<Result<_, _>>()?;
    Ok(Open { _paths: open })
}

/// each of `paths` that's in the store, open.
pub(crate) fn open_there(
    paths: impl Iterator<Item = StorePath>,
    dir: &StoreDir,
) -> Result<HashMap<StorePath, File>, EngineError> {
    paths
        .filter_map(|path| match one(&path, dir) {
            Ok(file) => file.map(|file| Ok((path, file))),
            Err(error) => Some(Err(error)),
        })
        .collect()
}

/// `path`, open, or none where it isn't in the store.
///
/// a collector finds it by reading each process's `/proc/<pid>/fd`: `findRuntimeRootsUnchecked` in
/// CppNix 2.35.3 src/libstore/local-gc.cc, and `LinuxLocalStore::findPlatformRoots` in Lix 2.96.0
/// lix/libstore/platform/linux.cc.
fn one(path: &StorePath, dir: &StoreDir) -> Result<Option<File>, EngineError> {
    match File::open(dir.display(path)) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(EngineError::Io {
            path: dir.display(path).into(),
            source,
        }),
    }
}
