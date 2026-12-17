//! the store the engine's sandbox tests build against. it's held in memory, with every path it
//! holds on disk in a store directory of its own, as a daemon's store has them. so a unit binds an
//! input from the store where production would. busybox is in it, the program every test's units
//! run.

use std::sync::Arc;

use shikumi_derivation::StorePath;
use shikumi_transport::MemoryStore;

#[derive(Debug, Clone)]
pub(crate) struct Store {
    memory: Arc<MemoryStore>,
    /// busybox's package, valid and referring to nothing, as a toolchain is.
    pub(crate) busybox: StorePath,
}

impl Store {
    pub(crate) fn new() -> Self {
        let memory = Arc::new(MemoryStore::on_disk().unwrap());
        let busybox = memory.insert_copy(&shikumi_testing::busybox_package());
        Self { memory, busybox }
    }

    /// the store, for an engine to take.
    pub(crate) fn shared(&self) -> Arc<MemoryStore> {
        self.memory.clone()
    }

    /// busybox's program, where a unit runs it.
    pub(crate) fn busybox_program(&self) -> String {
        format!("{}/bin/busybox", self.memory.dir().display(&self.busybox))
    }

    /// `script` as one whose output is a directory, which the owned sandbox makes before the
    /// program starts. a script that writes a file writes it as `out` inside. one that makes its
    /// directory itself makes it only if it isn't there.
    pub(crate) fn in_directory(&self, script: &str) -> String {
        if script.contains("$out/") {
            return script.replace("mkdir $out", "mkdir -p $out");
        }
        format!(
            "{} mkdir -p $out; out=$out/out; {script}",
            self.busybox_program()
        )
    }
}

impl std::ops::Deref for Store {
    type Target = MemoryStore;

    fn deref(&self) -> &MemoryStore {
        &self.memory
    }
}
