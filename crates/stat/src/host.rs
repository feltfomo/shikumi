//! the facts of the machine a process runs on that its readers need. they're the boot its caches
//! and kept sessions vouch for, and the procfs it reads processes from. a binary makes them once,
//! with [`Machine::here`], and hands them to every reader, so no reader takes the machine's on its
//! own and a test gives its own.

use shikumi_parallel::sched::Procfs;

use crate::Boot;

/// the boot and the procfs a process's readers take.
#[derive(Debug, Clone)]
pub struct Machine {
    pub boot: Boot,
    pub procfs: Procfs,
}

impl Machine {
    /// this machine's. it's the one place a binary reads them.
    pub fn here() -> Self {
        Self {
            boot: Boot::host(),
            procfs: Procfs::here(),
        }
    }

    /// none, a boot never known and a procfs with nothing in it. it's for a reader that's given no
    /// machine's, which then reads nothing of any machine.
    pub fn none() -> Self {
        Self {
            boot: Boot::unknown(),
            procfs: Procfs::nowhere(),
        }
    }
}
