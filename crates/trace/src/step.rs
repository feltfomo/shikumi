//! the kinds of step a build pays for: the one closed set a trace's spans and a benchmark record's
//! buckets both name, listed in step order.

shikumi_contract::closed_set! {
    /// a kind of step a build pays for. each is its own span in a trace and its own bucket in
    /// a record, so a cost the product pays can't hide inside another step or outside the
    /// timer.
    Step {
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
        /// copying a declaration's keyed files into a staged tree and hashing its NAR, the copy
        /// an evaluation reads.
        KeyedStage = "keyed-stage",
        /// moving staged keyed trees into the private store, read-only at Nix's canonical time.
        KeyedPlace = "keyed-place",
        /// registering placed keyed copies in the private store's database as valid paths.
        KeyedRegister = "keyed-register",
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
        /// adding outputs an executor produced itself to the store by content, where something
        /// asks the store for them.
        OutputAdd = "output-add",
        /// writing a generation by asking the store: adding its store tree's manifests and
        /// registering its root, or holding the newest generation's to find it unchanged.
        Rooting = "rooting",
        /// writing a generation by files alone: a link to the manifest the directory's root keeps
        /// already, with its lists, or finding the newest generation is the same set.
        RootingFiles = "rooting-files",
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
        /// unpacking a registry crate's archive into a unit's output, from exec to exit: Shikumi's
        /// own work, which runs no tool of the build's and so is no part of a build's floor.
        Unpack = "unpack",
        /// a unit's warm incremental state outside the compile: seeding the session it starts from
        /// and checking it, then keeping or publishing the one it leaves.
        IncrementalState = "incremental-state",
        /// setting a build's run directories aside once its units are done, off every unit's path,
        /// for the worktree's ingest owner to remove.
        SetAside = "set-aside",
        /// the build's own work on what it made, with nothing to wait for.
        Results = "results",
        /// writing the project model an editor reads, where the build was asked for one.
        ProjectModel = "project-model",
        /// naming the caller's variables a build's programs read and weren't given.
        CallerVariables = "caller-variables",
        /// giving the outputs the build hands back their stable names in Shikumi's cache, which
        /// the executables' places and the project model name.
        Naming = "naming",
        /// placing the build's executables where the person runs them.
        Install = "install",
        /// fetching paths from a binary cache into the store.
        Substitution = "substitution",
        /// the daemon's garbage collection, or a private store's.
        GarbageCollection = "garbage-collection",
        /// one step of keeping a cache in bounds beside its collection: evicting entries,
        /// sweeping what no run uses, pruning.
        CacheUpkeep = "cache-upkeep",
    }
}
