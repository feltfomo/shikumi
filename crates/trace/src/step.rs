//! the kinds of step a build pays for: the one closed set a trace's spans and a benchmark record's
//! buckets both name.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// declares [`Step`], its order and its names once: the enum, [`Step::ALL`], [`Step::index`] and
/// [`Step::name`] all come from the one list below, so nothing restates it.
macro_rules! steps {
    ($($(#[doc = $doc:literal])* $step:ident = $name:literal,)*) => {
        /// a kind of step a build pays for. each is its own span in a trace and its own bucket in
        /// a record, so a cost the product pays can't hide inside another step or outside the
        /// timer.
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
            JsonSchema,
        )]
        pub enum Step {
            $($(#[doc = $doc])* #[serde(rename = $name)] $step,)*
        }

        impl Step {
            /// every step, in step order.
            pub const ALL: &'static [Step] = &[$(Step::$step,)*];

            /// the step's place in step order, which is also its place in [`Step::ALL`].
            pub const fn index(self) -> usize {
                self as usize
            }

            /// the step's name, as traces and records write it.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$step => $name,)*
                }
            }
        }
    };
}

steps! {
    /// reading and writing the executor's own record of each unit's source and output, which a
    /// no-op and an edit start from.
    State = "state",
    /// opening the executor's connections to the store, which every command pays again.
    Connect = "connect",
    /// reading the client's Nix configuration, which every derivation build tells the daemon
    /// beside its cores.
    ClientConfiguration = "client-configuration",
    /// evaluating Nix expressions, where a build has any to evaluate.
    Evaluation = "evaluation",
    /// asking a language backend's own tools what to build, or checking the plan they gave last
    /// time still holds: for Rust, Cargo's metadata and unit graph and rustc's host and cfg, each
    /// a process of its own, or the plan cache's key.
    Planning = "planning",
    /// finding which unit sources changed: stats, reads and NAR hashing of the working tree.
    SourceScan = "source-scan",
    /// adding changed unit sources to the store as content-addressed paths.
    SourceAdd = "source-add",
    /// asking the store which paths are already valid.
    ValidityQuery = "validity-query",
    /// holding paths from garbage collection and asking which are valid, where the answer decides
    /// what's reused, named or rooted.
    Hold = "hold",
    /// computing `.drv` contents and paths in memory, or a node's file and path.
    DrvSynthesis = "drv-synthesis",
    /// computing a unit's source-reads key, once the action index has missed its derivation.
    ReadsKey = "reads-key",
    /// sending `.drv` files to the store.
    DrvWrite = "drv-write",
    /// a build request to the daemon, from send to reply: its sandbox setup and the builder
    /// itself are inside, because the daemon reports neither apart.
    Build = "build",
    /// re-adding built outputs at the content-addressed path their bytes give.
    Readdress = "readdress",
    /// adding outputs an executor produced itself to the store by content.
    OutputAdd = "output-add",
    /// a unit's output waiting for the build's room for outputs, from its ask to the room's
    /// grant, once its process is done. it's on no chain: the batch the adder makes room with
    /// carries the wait to whatever reads the output.
    OutputWait = "output-wait",
    /// writing the root manifest and registering its root.
    Rooting = "rooting",
    /// setting up a build's run once its walk and holds are done: its fused pairs' ends, its
    /// jobserver and the state its units share, until its first unit can start.
    RunSetup = "run-setup",
    /// creating the process a unit runs in, up to the point its sandbox setup starts.
    ProcessStart = "process-start",
    /// setting up a sandbox the executor owns: namespaces, mounts and identity maps.
    SandboxSetup = "sandbox-setup",
    /// running a compiler or a unit's builder, from exec to exit.
    Compile = "compile",
    /// running a linker, from exec to exit.
    Link = "link",
    /// a unit's warm incremental state outside the compile: seeding the session it starts from
    /// and checking it, then keeping or publishing the one it leaves.
    IncrementalState = "incremental-state",
    /// setting a build's run directories aside once its units are done, off every unit's path,
    /// for the worktree's ingest owner to remove.
    SetAside = "set-aside",
    /// fetching paths from a binary cache into the store.
    Substitution = "substitution",
    /// the daemon's garbage collection.
    GarbageCollection = "garbage-collection",
}
