//! the kinds of step a build pays for: the one closed set a trace's spans and a benchmark record's
//! buckets both name.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// declares [`Step`] and its order once: the enum, [`Step::ALL`] and [`Step::index`] all come from
/// the one list below, so nothing restates it.
macro_rules! steps {
    ($($(#[doc = $doc:literal])* $step:ident,)*) => {
        /// a kind of step a build pays for. each is its own span in a trace and its own bucket in
        /// a record, so a cost the product pays can't hide inside another step or outside the
        /// timer.
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
            JsonSchema,
        )]
        #[serde(rename_all = "kebab-case")]
        pub enum Step {
            $($(#[doc = $doc])* $step,)*
        }

        impl Step {
            /// every step, in step order.
            pub const ALL: &'static [Step] = &[$(Step::$step,)*];

            /// the step's place in step order, which is also its place in [`Step::ALL`].
            pub const fn index(self) -> usize {
                self as usize
            }
        }
    };
}

steps! {
    /// reading and writing the executor's own record of each unit's source and output, which a
    /// no-op and an edit start from.
    State,
    /// opening the executor's connections to the store, which every command pays again.
    Connect,
    /// reading the client's Nix configuration, which every derivation build tells the daemon
    /// beside its cores.
    ClientConfiguration,
    /// evaluating Nix expressions, where a build has any to evaluate.
    Evaluation,
    /// asking a language backend's own tools what to build, or checking the plan they gave last
    /// time still holds: for Rust, Cargo's metadata and unit graph and rustc's host and cfg, each
    /// a process of its own, or the plan cache's key.
    Planning,
    /// finding which unit sources changed: stats, reads and NAR hashing of the working tree.
    SourceScan,
    /// adding changed unit sources to the store as content-addressed paths.
    SourceAdd,
    /// asking the store which paths are already valid.
    ValidityQuery,
    /// holding paths from garbage collection and asking which are valid, where the answer decides
    /// what's reused, named or rooted.
    Hold,
    /// computing `.drv` contents and paths in memory.
    DrvSynthesis,
    /// sending `.drv` files to the store.
    DrvWrite,
    /// a build request to the daemon, from send to reply: its sandbox setup and the builder
    /// itself are inside, because the daemon reports neither apart.
    Build,
    /// re-adding built outputs at the content-addressed path their bytes give.
    Readdress,
    /// adding outputs an executor produced itself to the store by content.
    OutputAdd,
    /// writing the root manifest and registering its root.
    Rooting,
    /// creating the process a unit runs in, up to the point its sandbox setup starts.
    ProcessStart,
    /// setting up a sandbox the executor owns: namespaces, mounts and identity maps.
    SandboxSetup,
    /// running a compiler or a unit's builder, from exec to exit.
    Compile,
    /// running a linker, from exec to exit.
    Link,
    /// a unit's warm incremental state outside the compile: seeding the session it starts from
    /// and checking it, then keeping or publishing the one it leaves.
    IncrementalState,
    /// fetching paths from a binary cache into the store.
    Substitution,
    /// the daemon's garbage collection.
    GarbageCollection,
}
