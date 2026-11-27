//! `shikumi-bench cores`: a command's run broken down by step, from a record of what every CPU,
//! process and cgroup the run touched used while it ran. [`contract`] holds the record's lines,
//! whose schema is published; [`sampler`] records a command; [`step`] counts a job step in a
//! cgroup of its own; [`breakdown`] reads a record into rows and renders them; [`compaction`]
//! sets each job step beside the kernel's memory compaction over it; [`flushes`] sets each flush
//! step beside what it had to write; [`split`] holds a job's wall to the time rule.

mod breakdown;
mod compaction;
mod contract;
#[cfg(test)]
mod fixtures;
mod flushes;
mod sampler;
mod split;
mod step;

pub use self::breakdown::*;
pub use self::compaction::*;
pub use self::contract::*;
pub use self::flushes::*;
pub use self::sampler::*;
pub use self::split::*;
pub use self::step::*;
