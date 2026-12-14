//! `shikumi-bench cores`: a command's run broken down by step, from a record of what every CPU,
//! process and cgroup the run touched used while it ran, each submodule owning one part: the
//! record's lines, recording, counting a step, the breakdown and each reading set beside it.

mod breakdown;
mod compaction;
mod contract;
#[cfg(test)]
mod fixtures;
mod flushes;
mod io;
mod kernel;
mod memory;
mod sampler;
mod split;
mod stall;
mod step;
mod syscalls;
mod timers;
mod timings;

pub use self::breakdown::*;
pub use self::compaction::*;
pub use self::contract::*;
pub use self::flushes::*;
pub use self::io::*;
pub use self::kernel::*;
pub use self::memory::*;
pub use self::sampler::*;
pub use self::split::*;
pub use self::stall::*;
pub use self::step::*;
pub use self::syscalls::*;
pub use self::timers::*;
pub use self::timings::*;

/// the places in `items`, in time order by `at`, of the last item at or before `from` and the
/// first at or after `to`: the two readings that surround the stretch. none where either is
/// missing.
pub(crate) fn around<T>(
    items: &[T],
    at: impl Fn(&T) -> u64,
    (from, to): (u64, u64),
) -> Option<(usize, usize)> {
    let before = items
        .partition_point(|item| at(item) <= from)
        .checked_sub(1)?;
    let after = items.partition_point(|item| at(item) < to);
    (after < items.len()).then_some((before, after))
}
