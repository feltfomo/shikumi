# Shikumi architecture

This page says how Shikumi is put together: who owns what, how a build and a shell entry flow, and
which invariants hold. It's the map, and each part below owns one responsibility.
[The capabilities](../capabilities/README.md) say what Shikumi gives you, and a part with the same
name there says it for the part here.

Everything in these pages is an accepted target unless it says it's current, and the sections marked
**open** are mechanisms still being chosen, each with what decides it. Five parts are current:

- the repository's foundation: the gate, its checks in `tools/repo-check/`, the reader of Nix's
  internal-json log in `crates/nixlog/` that the gate shares with the harness and the CLI transport,
  and [the benchmark harness](bench.md);
- the base the core builds on: the path computation of
  [derivation synthesis](cutoff.md#derivation-synthesis), both implementations of
  [the store transport](store-transport.md), and the re-addressing and rooting that
  [early cutoff](cutoff.md#early-cutoff) and [roots](roots-and-state.md) rest on;
- the core's state and execution: the per-user state database, the records, confirmation and push
  path of [provenance](provenance.md), and [execution](execution.md), which is the action record,
  the dataflow scheduler, both executors, the build trace and the Rust [language
  backend](rust-backend.md);
- [the declaration layer](declarations.md)'s composition, catalog, checker, registry document and
  toolchain context;
- [the context cache](context-cache.md) and [the lock](lock.md) they're evaluated through.

## Shape

Target structure:

```mermaid
graph LR
  decl["project declarations<br/>(Nix)"] --> compose["declaration layer<br/>shikumi.lib (Nix)"]
  lock["shikumi lock"] --> core
  compose -->|"registry document,<br/>toolchain context"| core["core<br/>shikumi (Rust)"]
  src["source tree"] --> backends["language backends<br/>(Rust, in the core)"]
  backends --> core
  core -->|".drv files, sources,<br/>build requests"| transport["store transport"]
  transport --> daemon["nix daemon<br/>CppNix / Determinate / Lix"]
  daemon --> store[("/nix/store")]
  core --> env["shells, verbs, hooks,<br/>services, formatting"]
```

There are two halves. The **declaration layer** is Nix and is small: it turns project declarations
into the registry document and a toolchain context. The **core** is one Rust binary, `shikumi`, and
does everything that scales with the size of the repository: unit discovery, `.drv` synthesis,
scheduling, early cutoff, caching, and the environment features.

Shikumi doesn't own the Nix daemon, the store, the evaluator or the compilers. It talks to the
daemon, runs the host's evaluator, and drives unmodified compilers.

## The parts

| Part | Owns |
| --- | --- |
| [The declaration layer](declarations.md) | composition, the catalog, serialization, the checker, the producer and the toolchain context |
| [The context cache](context-cache.md) | what an evaluation may read, and its cached result |
| [The lock](lock.md) | the pinned inputs |
| [The core and execution](execution.md) | the process, both executors, the hand-over, the ingest owner and the generation |
| [The owned sandbox](sandbox.md) | what a unit's program sees, its slots and views |
| [Scheduling](scheduling.md) | build slots, unit work, admission, waits, the critical path, fused pairs, the jobserver and descriptors |
| [Derivations and early cutoff](cutoff.md) | `.drv` synthesis, re-addressing, a build's walk and the source-reads index |
| [The Rust backend](rust-backend.md) | the plan, units, flags, named libraries, reach nodes and crate ids |
| [Rust sources](rust-sources.md) | each package's source, what a unit read of it, hashing and source trees |
| [Rust below the crate](rust-incremental.md) | seeded incremental sessions, their keys, lifecycle and integrity |
| [The memory root](memory-root.md) | placement in memory, its bound and its upkeep |
| [Shikumi's cache](cache.md) | the front and disk tiers, stable names, leases, landing and eviction |
| [Provenance](provenance.md) | built and asserted outputs, confirmation and the push path |
| [Roots and state](roots-and-state.md) | the action index, GC roots, the record of store paths and the state database |
| [The store transport](store-transport.md) | the worker protocol and the CLI, and what works untrusted |
| [Environment features](environment.md) | the task engine, services, hooks, formatting, shells and queries |
| [Contracts](contracts.md) | every machine contract, and the build trace's lines |
| [The benchmark harness](bench.md) | how the harness measures and reads what it measured |
| [What the harnesses share](harnesses.md) | the fixture generators, and giving back what a job added to the store |
| [Scale](scale.md) | what each path costs at the largest repository Shikumi is designed for |
| [Invariants](invariants.md) | the rules this design's mechanisms hold, and the checks that prove them |
