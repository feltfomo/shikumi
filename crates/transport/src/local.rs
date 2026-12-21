//! a daemon's store and roots read as files, where this machine holds them: the local daemon at
//! the store directory every path is named in. a check made here opens no connection, so it can
//! decide what a build needs before the build has asked the daemon anything.

use std::path::{Path, PathBuf};

use sha1::{Digest, Sha1};
use shikumi_derivation::StorePath;

/// where a daemon's store paths and its indirect roots' registrations are on this machine's disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRoots {
    /// the directory a store path's base name is found in.
    store: PathBuf,
    /// the directory the daemon registers an indirect root in, a link per root.
    auto: PathBuf,
}

/// the local daemon's state directory, the default of CppNix, Determinate Nix and Lix. that
/// installers outside NixOS keep it there isn't verified. a daemon whose state is elsewhere makes
/// its registrations where this never looks, so a check of one fails and costs the build a query.
const STATE: &str = "/nix/var/nix";

impl LocalRoots {
    /// the directory the local daemon registers each indirect root in, a link per root.
    pub fn indirect_roots() -> PathBuf {
        Path::new(STATE).join("gcroots").join("auto")
    }

    pub fn new(store: impl Into<PathBuf>, auto: impl Into<PathBuf>) -> Self {
        Self {
            store: store.into(),
            auto: auto.into(),
        }
    }

    /// the local daemon's, at the default store directory, which has to be a directory of its
    /// own rather than a link to one: a path is then on disk where its name says.
    pub(crate) fn default_local() -> Option<Self> {
        let dir = shikumi_derivation::StoreDir::default();
        let store = Path::new(dir.as_str());
        let real = std::fs::symlink_metadata(store).is_ok_and(|metadata| metadata.is_dir());
        real.then(|| Self::new(store, Self::indirect_roots()))
    }

    /// where `path` is on disk.
    pub fn on_disk(&self, path: &StorePath) -> PathBuf {
        self.store.join(path.to_string())
    }

    /// the registration the daemon makes for an indirect root at `link`: a link named by the
    /// SHA-1 of the link's path in Nix's base 32, in `gcroots/auto` (`addIndirectRoot` in CppNix
    /// 2.35.3 `src/libstore/gc.cc`, and in Lix 2.95.4 and 2.96.0 `lix/libstore/gc.cc`).
    pub fn registration(&self, link: &Path) -> PathBuf {
        let digest = Sha1::digest(link.as_os_str().as_encoded_bytes());
        self.auto.join(shikumi_derivation::nix32(&digest))
    }

    /// whether the daemon's registration for `link` points back at it. a worktree moved or copied
    /// keeps its links, but the registration names where the link was made, so a collection that
    /// finds nothing there drops it and the link roots nothing.
    pub fn registered(&self, link: &Path) -> bool {
        std::fs::read_link(self.registration(link)).is_ok_and(|target| target == link)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // the name the daemon's rule gives this link. the rule was checked against every registration
    // a Lix 2.95.4 daemon had made. a different name would make every check miss the registration
    // and send every no-op to the store.
    #[test]
    fn a_registration_is_named_as_the_daemon_names_it() {
        let roots = LocalRoots::new("/nix/store", "/nix/var/nix/gcroots/auto");
        assert_eq!(
            roots.registration(Path::new("/home/u/w/.shikumi/roots/root")),
            Path::new("/nix/var/nix/gcroots/auto/s0dxscmkq6006g2d85f1ffpwqpf5psqz")
        );
    }
}
