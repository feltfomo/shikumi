//! the seeded generators of the workspaces Shikumi's harnesses build: the benchmark measures builds
//! of them, and the conformance harness checks the engine against them. a generator's parameters are
//! part of the benchmark records' contract, so its output for a seed is fixed.

mod rng;
pub mod rust_workspace;
pub mod tree;
