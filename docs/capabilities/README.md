# Shikumi capabilities

Shikumi is a build system and project registry for multi-language repositories, with the Nix store as
its cache. A repository declares its projects once, and Shikumi derives their builds, dev shells,
verbs, hooks, services and formatting from those declarations. Each language's compiler pipeline is
cut where an output can be cached on its own, so an edit rebuilds only the units it changed.

This page is the map of what Shikumi gives you. Each part says what one responsibility provides,
with a status on every statement in [the status vocabulary](../guides/capability-pages.md#status).
A part whose name matches one in [the architecture](../architecture/README.md) has its how-it-works
there, under the same name.

| Part | What a repository gets | Status |
| --- | --- | --- |
| [Where it runs](where-it-runs.md) | CppNix, Determinate Nix and Lix, on Linux (WSL 2 included) and macOS on Apple silicon | Accepted target |
| [Declarations](declarations.md) | projects that declare themselves, checked in one pass | Current |
| [Declarations reference](declarations-reference.md) | every field, type and finding code, generated | Current |
| [Registry document](registry.md) | one versioned JSON view of every project | Current |
| [The context cache](context-cache.md) | pure evaluation of exactly the keyed files, cached | Current |
| [Packages and toolchains](packages.md) | one catalog, one owner per setting | Current |
| [Lock](lock.md) | one lock for toolchains and third-party artifacts | Current for toolchains; third-party artifacts are a target |
| [Derivations and early cutoff](cutoff.md) | per-stage caching in the store, and cutoff on unchanged bytes | Accepted target; re-addressing current |
| [Provenance](provenance.md) | nothing unconfirmed in a shared cache | Current |
| [Roots and state](roots-and-state.md) | rooted outputs per worktree, eviction, one state database | Current |
| [Execution](execution.md) | two executors, a build that never waits on the store, traces | Current; queries are a target |
| [The owned sandbox](sandbox.md) | each unit sees only its declared inputs | Current, Linux |
| [Scheduling](scheduling.md) | dataflow on build slots, one jobserver, no unexplained waits | Current |
| [The memory root](memory-root.md) | work in memory when there's room | Current, Linux; verified on NixOS only |
| [Shikumi's cache](cache.md) | outputs kept without the daemon, under stable names | Current, Linux; verified on NixOS only |
| [The store transport](store-transport.md) | the daemon reached untrusted, locally or over `ssh-ng` | Current; remote cache and builders are a target |
| [Languages](languages.md) | C, Rust, Kotlin and Java, Python and Nushell | Accepted target; Rust current |
| [The Rust backend](rust-backend.md) | Cargo workspaces built per crate | Current |
| [Rust sources](rust-sources.md) | each package's source, and units rebuilt for what they read | Current |
| [Rust below the crate](rust-incremental.md) | rustc's work reused inside a crate | Current, Linux |
| [Environment](environment.md) | IDE models, derived tasks, per-worktree shells, services, hooks and formatting | Accepted target |
| [Testing Shikumi](testing.md) | Rust, Nix and conformance tests against all three implementations | Current |
| [Out of scope](out-of-scope.md) | what Shikumi deliberately doesn't do | Out of scope |

The benchmark harness that measures every speed claim isn't something a repository uses, so it has
[pages of its own](../bench/README.md).
