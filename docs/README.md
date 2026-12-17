# Shikumi docs

This is the front door to Shikumi's docs: every page, by title and first sentence. Each directory
answers one question: `capabilities/` what Shikumi gives you, `architecture/` how it works inside,
`bench/` how it's measured, `reference/` where to look something up, `guides/` how to work here,
and `records/` what happened. Start with the philosophy for the laws, the capabilities for what
Shikumi provides, and contributing to start working.

- [Shikumi design philosophy](philosophy.md): These are Shikumi's laws.

## What Shikumi gives you

- [Shikumi capabilities](capabilities/README.md): Shikumi is a build system and project registry for
  multi-language repositories, with the Nix store as its cache.
- [Where Shikumi runs](capabilities/where-it-runs.md): Shikumi runs on the three Nix implementations
  and on Linux, WSL 2 included.
- [Declarations](capabilities/declarations.md): A repository lists its projects in one manifest, and
  each project declares itself in one file of plain records.
- [Registry document](capabilities/registry.md): The registry document is one versioned JSON view of
  every project, produced from the declarations without building anything.
- [The context cache](capabilities/context-cache.md): Every evaluation of a repository's
  declarations runs in pure mode from a copy of exactly the files it may read.
- [Packages, overrides and toolchains](capabilities/packages.md): Every package a shell or step uses
  comes from one catalog, picked by name.
- [Lock](capabilities/lock.md): One lock per repository, Shikumi's own, pins every input Shikumi
  fetches by hash.
- [Derivations and early cutoff](capabilities/cutoff.md): Each language's pipeline is cut into units
  whose outputs are cached in the Nix store on their own.
- [Provenance](capabilities/provenance.md): Every output records how it was made, and nothing
  asserted reaches a shared cache until a sandboxed build confirms its bytes.
- [Roots and state](capabilities/roots-and-state.md): Each worktree keeps its live outputs rooted
  while the rest goes to the daemon's collection.
- [Execution](capabilities/execution.md): Two executors run the same actions, and a language backend
  never knows which one ran a unit.
- [The owned sandbox](capabilities/sandbox.md): Shikumi runs each unit's program itself,
  in a sandbox that shows it exactly its declared inputs.
- [Scheduling](capabilities/scheduling.md): A build's units run as dataflow on a fixed set of build
  slots, the unit heading the costliest chain first.
- [The memory root](capabilities/memory-root.md): A build works in memory when the machine
  has room.
- [Shikumi's cache](capabilities/cache.md): What the owned sandbox makes lives in a cache of
  Shikumi's own, one per user, which a build reads and writes without the daemon.
- [The store transport](capabilities/store-transport.md): Shikumi reaches the Nix daemon through the
  worker protocol or the Nix CLI, locally or over `ssh-ng`, always as a user the daemon doesn't
  trust.
- [Languages](capabilities/languages.md): Each language backend cuts its compiler pipeline where an
  output can be cached on its own.
- [The Rust backend](capabilities/rust-backend.md): A Cargo workspace builds through `shikumi
  build`, per crate, with the units and features Cargo would build.
- [Rust sources](capabilities/rust-sources.md): Each Rust package's source holds the files Git
  tracks and any file its code names.
- [Rust below the crate](capabilities/rust-incremental.md): A dev build of a crate starts from the
  session an earlier compile of it left.
- [Environment](capabilities/environment.md): From the same declarations, Shikumi gives each IDE its
  project model and derives the repository's tasks, shells, services, hooks and formatting.
- [Testing Shikumi itself](capabilities/testing.md): Shikumi's own behavior is tested in the tool
  that owns it.
- [Out of scope](capabilities/out-of-scope.md): What Shikumi deliberately doesn't do, so none of it
  is reintroduced without a ruling.

## How it works inside

- [Shikumi architecture](architecture/README.md): This page says how Shikumi is put together: who
  owns what, how a build and a shell entry flow, and which invariants hold.
- [The declaration layer](architecture/declarations.md): The declaration layer turns a repository's
  project declarations into the registry document, the toolchain context and shell environments.
- [The context cache](architecture/context-cache.md): The producer keeps what each part of a
  composition evaluated to, under a key that covers everything the evaluation could read.
- [The lock](architecture/lock.md): `shikumi.lock/` at a repository's root holds every input Shikumi
  fetches, by hash.
- [Derivations and early cutoff](architecture/cutoff.md): The core writes every unit's `.drv` itself
  and computes its path, and gives every built output its content-addressed path.
- [Provenance](architecture/provenance.md): Some mechanisms put an output in front of a consumer
  without a Nix sandbox having produced it from the unit's declared inputs.
- [Roots and state](architecture/roots-and-state.md): A worktree keeps its live outputs rooted
  through generations of manifests.
- [The core and execution](architecture/execution.md): The core is one process per command that runs
  a build's units through two executors behind one action record.
- [The owned sandbox](architecture/sandbox.md): The owned sandbox runs a unit's program itself, in
  unprivileged Linux namespaces.
- [Scheduling](architecture/scheduling.md): A build's units share a fixed set of build slots, one
  per running process, which go to the unit heading the costliest chain.
- [The memory root](architecture/memory-root.md): The file work around a compiler lands on whatever
  filesystem its directories are on, and a compiler beside it shares that filesystem's locks.
- [Shikumi's cache](architecture/cache.md): The outputs the owned sandbox makes live in a cache of
  Shikumi's own, and every worktree's warm sessions rest beside them.
- [The store transport](architecture/store-transport.md): All daemon access goes through one trait,
  `StoreTransport` in `crates/transport/`, with two implementations.
- [Language backends and the Rust backend](architecture/rust-backend.md): A backend is a Rust
  component compiled into the core that finds a language's units and makes their actions.
- [Rust sources](architecture/rust-sources.md): Each Rust package is one source in the store, a
  registry crate fetched by its checksum and any other package read from disk.
- [Rust below the crate](architecture/rust-incremental.md): Dev builds reuse work inside a crate
  through seeded incremental state, on plain stable rustc.
- [Environment features](architecture/environment.md): Each environment feature has one owner in the
  core, and each reads the registry document rather than its own copy.
- [Contracts](architecture/contracts.md): Every machine contract is JSON with a published schema,
  and changes only through a reviewed design change.
- [The benchmark harness](architecture/bench.md): The benchmark harness is a maintained component,
  the `shikumi-bench` crate in `bench/`, and it's current.
- [What the harnesses share](architecture/harnesses.md): The benchmark harness and the conformance
  harness each build Shikumi's own fixtures and give back what those builds added to the store.
- [Scale](architecture/scale.md): Shikumi is designed for repositories of 100k source files, a few
  thousand crates and many teams.
- [Invariants](architecture/invariants.md): The philosophy holds the laws every part keeps, and
  these are the invariants this design's own mechanisms hold.

## Measuring Shikumi

- [Benchmark harness](bench/README.md): `shikumi-bench`, in `bench/`, measures every speed claim
  Shikumi makes, every candidate's and every backend's, with the same fixtures.
- [Fixtures and records](bench/fixtures.md): The benchmark harness measures on fixtures that come
  out the same every time, against a Cargo baseline run the same way.
- [The bar](bench/bar.md): `shikumi-bench bar` takes `shikumi build` and Cargo with incremental on
  through every Rust scenario in the same rounds.
- [Reading a job](bench/readings.md): These readers take a job's `--records` and the traces it kept,
  and break its Shikumi builds down after the fact.
- [A wait for admission](bench/admission.md): `shikumi-bench bar admission` reads each wait for
  admission of 1 ms or more on a timed Shikumi build's critical path.
- [The daemon's side of a job](bench/daemon.md): Two readings name what the Nix daemon did while
  Shikumi waited on it, from a job's system-wide captures.
- [The owners' side of a job](bench/owners.md): Two readings name what the worktree's ingest owners
  did around a bar's timed builds.
- [Other measurements](bench/measurements.md): Beside the bar, the harness times the Rust backend
  and the engine's overhead on their own, and breaks any run's CPU down by step.

## Looking things up

- [Reference](reference/README.md): Pages to look things up in: an internal API and how to call it,
  and the references generated from the definitions they describe.
- [Declarations reference](reference/declarations.md): What a project's declaration and the
  repository's manifest may contain, and the finding codes the checker reports.
- [shikumi-parallel](reference/parallel.md): Which call of `shikumi-parallel` to reach for, and how
  to call it.

## How to work here

- [Contributing](guides/contributing.md): Everyone who changes this repository reads this page.
- [Writing docs](guides/writing.md): This guide covers every doc in `docs/`, whoever the reader is,
  and the comments in the code.
- [Placing docs](guides/placing.md): Where a doc goes depends on the question its reader brings.
- [Maintaining docs](guides/maintaining.md): A doc stays true because the change that makes it stale
  also updates it.
- [Capability pages](guides/capability-pages.md): How to write and keep a capability page.
- [Architecture pages](guides/architecture-pages.md): How to write and keep an architecture page.
- [Nix style](guides/nix-style.md): How Nix in this repository is designed: values before syntax,
  kernels and stages, laziness, the module system, layout and list order.
- [Rust style](guides/rust-style.md): How Rust in this repository is written: the lints the gate
  holds, manifests, errors, contracts, types, unsafe code, concurrency and tests.

## What happened

- [Descriptor table](records/descriptor-table.md): How many descriptors `shikumi build` holds open
  at once, on the benchmark's generated Rust workspace at three sizes, cold, on one 16-core Linux
  machine.
- [The context cache's collection, measured](records/context-cache-collection.md): What one
  collection of a private store cost when a miss ran it before returning.
- [The worker store's frame size, measured](records/frame-size.md): How long the worker store's add
  of one source takes at each frame size.
