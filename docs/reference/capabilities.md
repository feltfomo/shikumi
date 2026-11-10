# Shikumi capabilities

Shikumi is a build system and project registry for multi-language repositories, with the Nix store as
its cache. A repository declares its projects once, and Shikumi derives their builds, dev shells,
verbs, hooks, services and formatting from those declarations. Each language's compiler pipeline is
cut where an output can be cached on its own, so an edit rebuilds only the units it changed.

| Area                                                          | What a repository gets                                    | Status          |
| ------------------------------------------------------------- | --------------------------------------------------------- | --------------- |
| [Where it runs](#where-it-runs)                               | CppNix, Determinate Nix and Lix, on Linux and macOS on Apple silicon | Accepted target |
| [Declarations](#declarations)                                 | projects that declare themselves, validated in one pass   | Accepted target |
| [Registry document](#registry-document)                       | one versioned JSON view of every project                  | Accepted target |
| [Packages and toolchains](#packages-overrides-and-toolchains) | one catalog, one owner per setting                        | Accepted target |
| [Lock](#lock)                                                 | one lock for toolchains and third-party artifacts         | Accepted target |
| [Build graph](#build-graph)                                   | per-stage caching in the store, early cutoff, queries     | Accepted target |
| [Execution mechanism](#execution-mechanism)                   | how each unit actually runs                               | Accepted target |
| [Languages](#languages)                                       | C, Rust per crate, Kotlin and Java, Python and Nushell    | Accepted target |
| [Rust below the crate](#rust-below-the-crate)                 | caching finer than one crate                              | Accepted target |
| [IDE project models](#ide-project-models)                     | the model each IDE needs, from the build                  | Accepted target |
| [Steps and verbs](#steps-verbs-and-tasks)                     | derived tasks, cached steps and tests                     | Accepted target |
| [Shells](#shells)                                             | focused and global shells for bash, zsh and fish          | Accepted target |
| [Services](#services)                                         | per-worktree services under Shikumi's own supervisor      | Accepted target |
| [Hooks](#hooks)                                               | per-project format and lint hooks, per worktree           | Accepted target |
| [Formatting](#formatting)                                     | one formatter per file, cache shared across worktrees     | Accepted target |
| [Formatting mechanism](#formatting-mechanism)                 | treefmt wrapped, or Shikumi's own                         | Open            |
| [Rust tests](#testing-shikumi-itself)                         | Shikumi's own Rust tested under nextest                   | Current         |
| [Store conformance](#store-conformance)                       | paths, transports and cutoff checked against all three    | Current         |
| [Nix tests](#testing-shikumi-itself)                          | nix-unit tests of the Nix side                            | Accepted target |
| [Benchmark fixtures](#benchmark-fixtures)                     | seeded fixtures, the Cargo baseline, the result record    | Current         |
| [Out of scope](#out-of-scope)                                 | what Shikumi deliberately doesn't do                      | Out of scope    |

## Where it runs

| Target                     | Role                                                    | Status          |
| -------------------------- | ------------------------------------------------------- | --------------- |
| CppNix and Determinate Nix | primary                                                 | Accepted target |
| Lix                        | supported; all three implementations have to work       | Accepted target |
| Linux, any distribution    | target platform                                         | Accepted target |
| macOS on Apple silicon     | target platform, unverified until a test machine exists | Accepted target |
| macOS on Intel             | not a platform                                          | Out of scope    |
| Windows                    | not a platform                                          | Out of scope    |

Shikumi uses only what the three Nix implementations share, runs as an untrusted daemon user and
never changes the host's Nix. Intel macOS is out because the pinned nixpkgs no longer builds for it,
and Shikumi's Nix side depends on that nixpkgs alone. Shikumi itself doesn't use devenv, and a repository that adopts it
needs no devenv either: Shikumi owns what devenv would have done.

## Declarations

Status: accepted target.

- **Projects declare themselves.** A project has one declaration file in its own directory. A
  repository lists its projects in one manifest; nothing is discovered by scanning, and joining is a
  reviewed change to that list.
- **Schema.** Required fields have no silent default. Enumerations are closed. Paths and globs are
  typed.
- **Validation in one pass.** Every finding across every project is reported at once, each naming its
  option path and the file that defined it. Every entry point refuses the same declarations: build,
  shell, verb, hook, service and query.
- **Diagnostics as data.** The registry document carries its diagnostics, and consumers refuse a
  document with an error.
- **Extension namespace.** A repository adds its own metadata, such as a project kind or a docs
  layout, under a namespace it validates with its own schema. Shikumi passes it through to the
  document unchanged.
- **Compositions.** The global composition, at the repository root, holds every project plus the
  remainder. A focused composition, inside a project, holds that project and the toolchains it names,
  and runs that project's whole loop on a clean machine.
- **The remainder.** Sources no project owns are a scope of their own, with their own format, lint and
  checks, in the global composition.
- **The API** keeps devenv's shape: a flat set of small records with one edge model. Optional fields
  add typed parameters, sensitive inputs, confirmation, a timeout and locks, plus a generated CLI with
  listing, planning and completions.

People author declarations in Nix, and the real Nix evaluator runs them.

## Registry document

Status: accepted target.

- A versioned JSON document, `shikumi.registry`, with a schema and a major and minor version.
- It holds no store paths and no command strings, and two worktrees of one commit produce identical
  bytes.
- It's available as a store path to every step, command and service, in global and focused
  compositions alike.
- Producing it creates no state in the checkout.
- A read-only viewer prints the project list, one project's detail, or the document.

## Packages, overrides and toolchains

Status: accepted target.

- **Catalog.** Every package a shell or step may use is named once, in the repository's catalog.
  Projects pick by name. A package outside the catalog is refused.
- **Conflicts.** Two definitions of one name on the shell's path, propagated inputs included, are
  refused with both files named. That's the check that catches a JDK 21 against a JDK 25.
- **Overrides.** One overlay on the pinned nixpkgs. Each entry states why it exists and what lets it
  go.
- **Single-owner toolchain settings.** A setting such as the JDK or the Rust toolchain has exactly one
  owning project. Other projects import it by name, and a second definition is refused.
- **Repository tools** are built as derivations, so entering a shell never compiles a tool.

## Lock

Status: accepted target.

- One lock, Shikumi's own, holds everything. Toolchain inputs, nixpkgs and nix-unit, are pinned there
  and fetched by hash. Shikumi doesn't evaluate through flakes, which copy the whole source tree into
  the store on every evaluation miss.
- Third-party artifacts, such as crates and Maven artifacts, are pinned in the same lock:
  content-addressed, one entry per artifact, sorted, sharded by ecosystem and package so merges stay
  local, and searchable with grep. Each entry becomes a fixed-output derivation.
- Native lock data is reused where it carries a usable hash. `Cargo.lock` checksums are the sha256 of
  the `.crate` file. Where an ecosystem gives only sha1 or nothing, as Gradle does, Shikumi records
  sha256 and the URL itself.
- The lock's format is JSON lines with a published schema, one object per artifact per line.
- One lock per repository. No per-directory copies.

## Build graph

| Capability                                                 | Status          |
| ---------------------------------------------------------- | --------------- |
| Cut points per stage                                       | Accepted target |
| Early cutoff on all three implementations                  | Accepted target |
| Re-addressing, the mechanism early cutoff rests on         | Current         |
| Evaluation outside the per-edit loop                       | Accepted target |
| Third-party dependencies from the lock                     | Accepted target |
| Rust's registry crates from `Cargo.lock`, as fixed outputs | Current         |
| Escape hatches for generated code and build-time plugins   | Accepted target |
| Rust's build scripts and proc macros as units              | Current         |
| Non-redistributable marks, refused by the push path       | Current         |
| Affected query, dependency queries, "why did this rebuild" | Accepted target |
| Build traces                                               | Current         |
| An action index of the outputs units gave                  | Current         |
| Root generations per worktree                              | Current         |
| Eviction through a shared warm manifest                    | Current         |
| Pushing to a local binary cache                            | Current         |
| Remote cache and builders                                  | Accepted target |
| Provenance records and the push path's refusal             | Current         |
| Confirmation of asserted outputs by a sandboxed build      | Current         |

- **Cut points per stage.** Each language backend declares the stages of its pipeline where an output
  can be cached on its own, the unit of work at each stage, its declared inputs, and the
  reproducibility flags it needs. Stages stack.
- **Early cutoff.** A rebuilt unit whose output is byte-identical stops the rebuild there, on CppNix,
  Determinate Nix and Lix alike. Shikumi does this itself by re-adding outputs as content-addressed
  store paths, without content-addressed derivations.
- **Re-addressing** is current: given built outputs, Shikumi computes each one's content-addressed
  path from the NAR hash and references the daemon records, and sends bytes only for a path that
  isn't valid yet. An output that refers to its own store path is refused, naming the output. The
  conformance checks prove the cutoff end to end on every implementation. The engine re-addresses
  every unit a derivation builds, and a unit whose rebuilt output keeps its bytes stops the rebuild
  there: its dependents' actions are the ones already built.
- **Evaluation outside the per-edit loop.** A one-file edit costs work proportional to the units it
  touches, not to the size of the repository.
- **Third-party dependencies** are fixed-output derivations from the lock, fetched one by one. Rust's
  are current: each crates.io crate in `Cargo.lock` downloads by its checksum and is unpacked by a
  unit. A git dependency is read from the checkout Cargo made, as a path dependency is.
- **Escape hatches.** Code generation, Rust build scripts, proc macros, annotation processors and
  compiler plugins are declared steps with declared inputs and outputs. Rust's are current: a build
  script is compiled and run as two units, its directives reach the crates Cargo would pass them to,
  and a proc macro is a unit built for the host. A step that can't declare its
  inputs is marked impure, runs outside the cache, and is reported as such.
- **Non-redistributable outputs.** An output can be marked so it's never pushed to a public binary
  cache, such as a third-party jar whose licence forbids redistribution. The mark is current, recorded
  beside the output's provenance; the declarations that set it are targets.
- **Affected query.** Given a change, Shikumi reports every unit, test and verb it affects, and scopes
  a gate to them.
- **Queries.** Dependencies, reverse dependencies, and why a unit rebuilt.
- **Traces.** Every build can record where its time went: evaluation, `.drv` writing, store round
  trips, holds, sandbox setup, compiling and linking, per unit, and which executor ran each unit or
  that it was reused. Traces are maintained product, not a debugging aid. The format is current: JSON
  lines with a published schema, `crates/trace/schema/trace.schema.json`, whose steps are the ones a
  benchmark record's buckets name.
- **Action index.** Each unit's derivation names the content-addressed output it gave, whichever
  executor ran it, so a build reuses an output without running anything once a hold says the store
  still has it. A no-op build is one read of the index and one hold. A row whose output the store
  has lost goes at the warm manifest's next refresh. The index is local; the cache side is a
  target.
- **GC roots.** Each worktree's live outputs stay rooted through one manifest per build, kept as a
  bounded number of generations under the worktree's `.shikumi/roots/`. Concurrent writers in one
  worktree never lose or tear a generation. Deleting a worktree releases what only it rooted to the
  daemon's next collection. A large set is a tree of manifests, so a build that changes a few outputs
  re-adds little. Roots go through the local daemon only: a root is a link on the daemon's machine,
  so over `ssh-ng` it's refused. All of this is current; the scheduler that writes a generation per
  build isn't built.
- **Eviction.** Nix GC has no notion of least recently used, so Shikumi keeps a warm manifest of the
  outputs any worktree used recently, with its own last-used times in the per-user state database. An
  output stays rooted until it goes unused for the expiry, then the daemon's next collection can take
  it. Each refresh also drops the action index's rows whose output the store has lost. The
  mechanism is current; the scheduler that records hits isn't built.
- **Remote cache and builders.** Shikumi pushes to and substitutes from binary caches, and sends
  builds to remote daemons over `ssh-ng`, as an untrusted daemon user. Two things need the machine's
  admin, and Shikumi detects and reports each when it's missing: a Shikumi cache in
  `trusted-substituters` with its key in `trusted-public-keys`, and, for remote builders, Shikumi's
  signing key trusted by the remote.
- **Provenance.** Every output is either built by a sandboxed derivation or asserted by Shikumi: warm
  state, fingerprint reuse, or Shikumi running the compiler itself. Asserted outputs are never pushed
  to a shared cache until a sandboxed build confirms them. The records and the push path's refusal are
  current: a push is refused, and nothing uploaded, when a pushed output has no record, when anything
  in its closure or among the inputs of the derivations that built it is asserted, or when the cache
  is public and anything is marked. Pushing goes to a local file binary cache; substitution and
  signing are targets.
- **Confirmation** is current. An asserted output becomes built when the action that produced it,
  built as a derivation in its own output family, gives the bytes its record holds. Other bytes leave
  it asserted; an action in another family is refused before anything builds. An output family is
  the flags, incremental mode among them, that decide what bytes a unit's build gives.
- **State.** Provenance records and last-used times live in one per-user state database, which
  concurrent commands in any worktree write without losing each other's writes. Within a command,
  writes queued together commit together, each rolling back alone if it fails, and every commit
  reaches the disk. A newer Shikumi opens an older database by migrating it, and an older one
  refuses a newer database.

## Execution mechanism

| Capability                                                          | Status          |
| ------------------------------------------------------------------- | --------------- |
| Both executors behind one action record, scheduled as dataflow      | Current         |
| The owned sandbox on Linux                                          | Current         |
| One derivation per unit                                             | Current         |
| Falling back to derivations where the sandbox can't start, saying why | Current       |
| A crate's metadata and codegen as one process, its metadata released early | Current |
| One jobserver for the owned sandbox's programs and their threads    | Current         |
| Seeding a Rust unit's incremental state in the owned sandbox        | Accepted target |
| Every unit as a derivation on macOS                                 | Current, unverified on macOS |

Two executors run the same actions, and a language backend never knows which one ran a unit.

| Executor | Runs | Its outputs |
| --- | --- | --- |
| The owned sandbox | the edit loop on a developer's machine | asserted, local only |
| One derivation per unit | confirmation, CI, the push path and remote builders | built, shareable |

- **Dataflow.** A unit starts as soon as its own inputs have outputs, never by graph level, and at
  most a build's slot count run at once, whichever executor runs them. Ctrl-C stops a build: every
  unit's processes are killed, and the daemon stops its builds and drops what the build held.
- **The owned sandbox.** Shikumi runs the unit's program itself and adds its output to the store by
  content. A unit sees only its declared inputs and their closure, read-only, and the program sees
  what a daemon's Linux sandbox would show the unit's derivation: the same arguments, environment,
  output path, working directory, user and `/etc`, though not the daemon's empty list of
  supplementary groups, which an unprivileged sandbox can't drop. It has no network and gains no
  privilege, and
  nothing it starts outlives it. It needs unprivileged user namespaces and Linux 5.12 or later, and
  builds against the local daemon's store.
- **Where the sandbox can't start**, every unit runs as a derivation, and Shikumi says which
  restriction stopped it and what would lift it: Ubuntu's AppArmor restriction, on by default from
  24.04, `kernel.unprivileged_userns_clone`, `user.max_user_namespaces`, or a kernel without user
  namespaces.
- **macOS.** There's no per-unit sandbox on macOS, since no Seatbelt profile provides one, so every
  unit runs as a derivation there.
- **One derivation per unit.** The daemon builds each unit in its own sandbox, and its output is
  re-addressed by content. Batched derivations aren't provided.
- **Fused pairs.** In the owned sandbox, a crate's metadata unit and codegen unit run as one rustc
  process, which holds one build slot: the metadata unit is done, and its dependents start, once the
  `.rmeta` is written, while codegen goes on. Its output is the bytes a derivation stopped at the
  `.rmeta` gives. One derivation per unit runs the two apart, and a trace says which units ran fused.
- **Jobserver.** Every program the owned sandbox runs holds a token of one pool, a token per core, and
  rustc takes one more for each codegen thread beyond its own, so programs side by side don't
  oversubscribe the machine.
- **Transport.** Both use the worker protocol over the local daemon's socket by default.

The build graph's capabilities above hold whichever executor ran a unit. The conformance checks build
the same actions with both on every implementation and compare the bytes.

## Languages

The cut points are the ones known so far.

| Language        | Cut points                                                                                  | Status          |
| --------------- | ------------------------------------------------------------------------------------------- | --------------- |
| C               | header discovery, compile to `.o`, archive for shared layers, check steps gating link, link | Accepted target |
| Rust, per crate | metadata, codegen, build scripts, proc macros built for the host, link                      | Current         |
| Kotlin and Java | per source set, with ABI-jar cutoff through `jvm-abi-gen`                                   | Accepted target |
| Python, Nushell | format, lint and test steps; no compile                                                     | Accepted target |

- **C.** Assembly and preprocessed `.i` output aren't worth a unit each. clang and gcc are separate
  toolchain identities.
- **Rust.** Per crate is the baseline, not the end state: the goal is granularity below the crate. A
  Cargo workspace builds through Shikumi from `cargo metadata` and `Cargo.lock`, with Cargo's dev
  profile at opt-level 0 and no incremental state, and two clean builds from different checkouts give
  the same bytes. The units are the ones `cargo test --no-run --workspace` builds, each with the
  features Cargo builds it with; doctests aren't built. A test that writes beside its sources or updates snapshots doesn't yet
  behave as it does under Cargo: its `CARGO_MANIFEST_DIR` is its package's source in the store, which
  is read-only.
- **Kotlin and Java.** Pinned downloads and binary patches are derivations. Until native JVM support
  lands, Gradle may run as one opaque offline step.

## Rust below the crate

| Capability                                                  | Status                             |
| ----------------------------------------------------------- | ---------------------------------- |
| Store-seeded incremental state for dev builds, on Linux     | Accepted target                    |
| Store-seeded incremental state on macOS                     | Limited, waits on a macOS mechanism |
| Cross-crate reuse on an interface hash                      | Limited, waits on upstream rustc   |

- **Store-seeded incremental state.** A dev build of a crate starts from a snapshot of an earlier
  rustc session, so an edit reuses rustc's work inside the crate. It runs on plain stable rustc, with
  Cargo's codegen-unit count and the wild linker. There's no custom codegen driver.
- **Snapshots are trusted input.** rustc doesn't verify its incremental cache, so only Shikumi
  produces snapshots, and only one a sandboxed build produced from an empty start is shared. A
  snapshot is used only for the same crate, toolchain, target, flags, features, cfgs and the
  environment variables the crate read; anything else is a miss.
- **Warm-built outputs are asserted** and confirmed by a cold sandboxed build with the same flags,
  incremental mode included. Builds with different flags never confirm each other.
- **macOS** builds Rust per crate and reports seeding as not supported, because seeding needs fixed
  paths that only the Linux sandbox gives.
- **Across crates** nothing is reused: rustc records each dependency's crate hash in a dependent, so
  reuse waits on rustc recording the public-API hash there instead, so a dependent rebuilds.

## IDE project models

| Capability                         | Status          |
| ---------------------------------- | --------------- |
| `rust-project.json`                | Current         |
| `compile_commands.json`            | Accepted target |
| A project model for JVM IDEs       | Accepted target |

Every compiling backend also generates the IDE's project model, because the IDE can't read it from a
build tool Shikumi has replaced: `compile_commands.json` for clangd, `rust-project.json` for
rust-analyzer, and a project model for JVM IDEs. `rust-project.json` comes from a finished build, with
a workspace member's crates rooted at its files on disk, the standard library from the toolchain's
sources, and each build script's `OUT_DIR` and each proc macro's library from the build's outputs.

## Steps, verbs and tasks

Status: accepted target.

- **Projects declare steps, never tasks.** Shikumi derives the tasks.
- **Verbs** are derived aggregates over steps. The defaults are `fmt`, `check`, `test`, `gate` and
  `gate-full`; a repository can rename them or add its own. The root verb aggregates every project and
  the remainder.
- **Ordering and selection are separate.** `after` orders steps within a run and never pulls a step
  into it. `afterVerbs` expands to every step a verb selects. A step that waits for a verb selecting it
  is refused.
- **Resource classes.** A step can be exclusive or shared within a run, and can hold named checkout
  resources as locks, taken in a fixed order. A lock is never an edge.
- **Requirement tags.** Free-form tags such as `gpu` or `display` reach the scheduler. The vocabulary
  belongs to the repository.
- **Lease hook.** A step class can be wrapped by a lease provider the repository names. Shikumi
  doesn't ship a lease.
- **Cached steps.** A step with fully declared inputs becomes a derivation and is skipped when they're
  unchanged.
- **Cached tests.** A test target is a derivation, so an unchanged test with unchanged inputs isn't
  run again. Execution follows nextest's model: list the tests, run each in its own process, partition
  stably.
- **Output.** A step's output is visible on success as well as failure.
- **Declared outputs.** A step declares the paths it writes, and two steps declaring overlapping paths
  are refused with both named.
- **Generated files.** A repository can declare files generated from the registry, such as
  CODEOWNERS. Shikumi writes them and a check reports drift.
- **Commands.** Named entry points on the shell's path, with argument forwarding and optional typed
  parameters.

## Shells

Status: accepted target.

- **Activation replaces the path.** The caller's PATH doesn't leak in, and nothing is appended.
- **Environment variables** are declared on projects and toolchains, and reach shells and steps
  alike. Two definitions of one variable are refused with both files named.
- **Entry tasks and banner.** A project can declare steps that run on shell entry, and a banner.
- **Cached entry** in 0.2 s or less when nothing changed. Invalidation is exact.
- **Focused and global** shells follow the compositions.
- **Shells for the user's shell.** Bash, zsh and fish at least.
- **Entry refuses invalid declarations** instead of opening a shell over them.

## Services

Status: accepted target.

- **User-level services.** A project declares long-running workers that run in the checkout: started
  by name, foreground or background, one instance per worktree, stopped with SIGTERM and then SIGKILL
  after a timeout. A service runs without entering the shell.
- **Readiness, dependencies, logs and restart policy** are part of a service declaration. Background
  services run under a per-worktree Shikumi supervisor that applies the restart policy, so restarts
  work whether or not a Shikumi command is running.
- **Native services.** Shikumi provides the unopinionated ones most repositories need. A project
  declares its own by pointing at a program. A doc tool is a service the repository declares, not one
  Shikumi ships.
- **Soft pre-run services.** A bounded advisory service can run before steps without ever failing a
  verb.

## Hooks

Status: accepted target.

- **Derived from the registry.** Per-project format and lint hooks, scoped to the project's directory,
  plus remainder hooks. Each staged file is checked by exactly one format hook and one lint hook.
- **Per worktree.** Each worktree owns its hook shims. Removing one worktree leaves the others
  working.
- **The installer owns its shims.** It writes them, retires stale ones and reports drift. A
  conflicting hooks path fails setup and stops shell entry.
- **No shell needed.** Hooks run on a fixed tool path.

## Formatting

Status: accepted target.

- **A format multiplexer** owned by Shikumi. Formatters are declared per project scope, with the
  remainder as its own scope. Each file has exactly one formatter.
- **A missing formatter fails only its own scope.** treefmt v2 refuses to start at all in that case.
- **The cache is shared across worktrees**, keyed by file content and formatter identity.

### Formatting mechanism

Status: open.

The candidates are wrapping treefmt or building Shikumi's own. Either has to keep the guarantees
above, including a missing formatter failing only its own scope.

## Testing Shikumi itself

| Capability                                                                           | Status          |
| ------------------------------------------------------------------------------------ | --------------- |
| Nix evaluation and module behavior tested in pure Nix with nix-unit and flake checks | Accepted target |
| Rust behavior tested with nextest                                                    | Current         |
| Store paths, transports and cutoff conformance-tested against all three, on Linux    | Current         |
| Benchmark fixtures                                                                   | Current         |

The gate's `nextest` check runs every workspace test today. nix-unit is pinned in the flake, and the
first Nix logic lands with its tests.

### Store conformance

Status: current on Linux; unverified on macOS.

Every store path Shikumi computes has to equal, bit for bit, what each Nix implementation computes,
and both store transports, early cutoff and roots have to work against each one as a user the daemon
doesn't trust. The gate checks that against four implementations, each in its own NixOS VM:

| Implementation  | Version | Built from                                  | Worker protocol |
| --------------- | ------- | ------------------------------------------- | --------------- |
| CppNix          | 2.35.3  | the pinned nixpkgs                          | 1.37            |
| Determinate Nix | 3.24.2  | its source tag, with nixpkgs' Nix packaging | 1.37            |
| Lix             | 2.95.4  | the pinned nixpkgs                          | 1.35            |
| Lix             | 2.96.0  | the pinned nixpkgs                          | 1.35            |

In each VM, a user the daemon doesn't trust runs `shikumi-conformance` three times: through the Nix
CLI, through the worker protocol on the daemon's socket, and through `ssh-ng` to the same machine as
the same user. Each run computes paths with the derivation crate, sends them through its transport
and records its value beside the daemon's for every check:

- **`.drv` paths and the file's exact bytes**, for derivations with no inputs, input sources, input
  derivations two levels deep, several outputs, flat and recursive fixed outputs, a fixed output with
  inputs, inputs that share a hash modulo, and every string escape the `.drv` format has.
- **Output paths**, as a real build of each derivation reports them, and each output's NAR hash. One
  derivation is built alike in all three runs, and the VM test checks that their reports agree on it.
- **Content-addressed source paths**, with and without references, as the daemon registers them. A
  path computed wrong is refused, and an output that refers to itself is refused as a source.
- **NAR reads**: a built output's NAR, streamed back, hashes as the bytes its build wrote.
- **Early cutoff**: a unit rebuilt from a changed derivation with the same bytes re-addresses to the
  path it had, sending no NAR bytes, so its dependent's `.drv` is the one already there and its output
  is valid with nothing built. A changed output gives a new address and a dependent that has to build.
  An output that refers to itself is refused, naming it, and nothing is registered for it.
- **Cancellation**: a build whose future is dropped stops its builder, and its output never appears.
- **Holds**: a path held by a hold survives a delete until the hold is dropped. A unit built as a
  derivation while its `.drv` is deleted between its add and its build, and its output between its
  build and the read that re-addresses it, with every idle pooled connection retired at each point,
  still builds, and both paths stay. The CLI transport holds through `nix-store --serve --write`.
- **Roots**: a manifest rooted through an indirect root keeps itself and everything it names through
  a collection that takes an unrooted control added the same way. Of three root generations in a
  worktree that keeps two, the oldest's own paths are collected. A deleted worktree's dangling root
  goes, taking only what nothing else roots. In the warm manifest, an output hit again stays and an
  expired one is collected. Over `ssh-ng` the root is refused.
- **Push**: an asserted output is refused and stays out of the cache; a built one is uploaded to a
  local binary cache, and the implementation's own `nix store verify` reads it back.
- **Executors**: the overhead fixture's empty output, a unit reading it, a unit writing everything a
  builder sees, and a fixture crate compiled at opt-level 0 give the same output path from the owned
  sandbox as from one derivation per unit. The owned sandbox starts as the untrusted user.
- **Confirmation**: an asserted output rebuilt in its own family with its bytes is confirmed, one
  rebuilt with other bytes isn't, and an action in another family is refused.
- **Fallback**: in a process the kernel refuses a user namespace, the engine falls back to
  derivations, says why, and gives the same outputs.
- **Ctrl-C**: a build interrupted while a unit runs, through either executor, leaves none of the
  unit's processes running, and the output its build held isn't a root.
- **Trust**: the daemon reports the user as untrusted, on the socket and on the far side of `ssh-ng`.

The owned sandbox binds its inputs from the machine's own store, so the executor, confirmation,
fallback and Ctrl-C checks run on the socket and the CLI; over `ssh-ng` the derivations alone run.

What each daemon answers a user it doesn't trust, from the runs on the socket and over `ssh-ng`:

| Operation                                                   | CppNix 2.35.3 and Determinate Nix 3.24.2 | Lix 2.95.4 and 2.96.0 |
| ----------------------------------------------------------- | ---------------------------------------- | --------------------- |
| Add a content-addressed path, with references or without   | accepted when the address reproduces     | the same              |
| Add a `.drv`, then build it                                 | accepted                                 | the same              |
| Build an input-addressed derivation it's sent whole         | refused, whether or not it's in the store | the same             |
| Register an indirect root                                   | accepted                                 | the same              |
| Collect garbage                                             | accepted                                 | the same              |
| Make a permanent root on the daemon's side                  | refused on the socket, accepted over `ssh-ng` | no such operation |

Shikumi relies on the first five, which are checks; the last two rows are notes. A permanent root
goes through over `ssh-ng` on CppNix and Determinate Nix because their `nix-daemon --stdio` runs
operations itself, as trusted, against the daemon behind it, which still judges each path it's sent.
Shikumi makes the link and registers an indirect root instead, the same on every implementation.

The harness exits non-zero when any value differs. `--perturb <case>` alters one case's computed
values, and `--remove readdressing` or `--remove root` leaves that step out, to show the checks fail.
The checks need KVM, so they don't run on macOS. The Determinate Nix build leaves out its wasm
builtins, Sentry and OpenTelemetry, none of which touch the store.

## Benchmark fixtures

Status: current.

Every candidate's and every backend's speed claims are measured with the same fixtures, as
[the philosophy](../philosophy.md#speed-is-measured-not-claimed) requires. `shikumi-bench`, in
`bench/`, provides:

- **A seeded Cargo workspace generator.** Crate count, depth, dependencies per crate, modules,
  functions and the share of generic functions are tunable, with an optional large crate. A seed gives
  the same bytes on every release, and generating prints the fixture's digest.
- **An overhead fixture.** A graph of units whose builders do nothing, wide for throughput or a chain
  for latency, so a measurement of it is the floor cost an executor adds per unit.
- **The Cargo baseline.** Plain Cargo builds a generated workspace in place, each build reusing the
  session the previous one left, through five scenarios: cold, no-op, a private function edit, a
  public signature edit, and an edit to a file in the hub's crate directory that rustc never reads,
  whose rebuilt output is byte-identical. It runs with incremental compilation on and off.
- **The result record.** One JSON line per measured build, in a published schema at version 4, so
  comparing a candidate with the baseline is a join on the record's fields. Each record names the
  commit that measured it, which run of its campaign it came from and, for a candidate with build
  slots, how many; one without them is refused. It carries its wall and CPU time, a bucket per kind of step the build paid for, and the outcome its scenario
  claims: units built and skipped against the fixture's model, bytes sent, the outputs' identity
  against a reference, and, for incremental units, how many started from a session and how much of
  it rustc reused. Scenarios cover the Rust fixture, the overhead fixture's per-unit overhead and
  latency floor, substitution, garbage collection and path registration.
- **The engine's overhead.** `shikumi-bench overhead` builds the overhead fixture through the engine
  with either executor, every unit new to the store, and appends a record per build whose buckets
  come from the build's own trace. With `--again` it builds the fixture once untimed and syncs the
  disk, so the first build's writeback isn't timed, then times a second command over the same
  state, unchanged or with one leaf edited, and writes that command's trace, from which the hold's
  share of a no-op or an edit is read. An edit runs the leaf and the
  units that take its output, whose identical outputs cut it off there, and the command stops if
  the second build runs anything else.
- **The store's own operations.** `shikumi-bench store populate` fills a store to a size, and
  `store gc` measures the daemon's collection while a worktree's root generations keep part of a
  fresh unit set, one record per collection. `store delete` frees the same store by one
  `nix store delete --skip-live` naming what the worktree stopped rooting, still-rooted units among
  them, and checks that the delete took nothing else; `--one-path` times one call naming a single
  path nothing refers to. All three change the store for good, so they refuse to run on a machine
  whose store isn't declared disposable. The flake's `measure-gc-*` packages are NixOS VMs, one per
  implementation and store layout (the image with an overlay, the same with auto-optimise-store,
  and a plain ext4 store), that declare theirs; they're never part of the gate.
- **Self-checking records.** A record doesn't parse unless its buckets cover every step its
  mechanism pays in its scenario, inside its timer, and its outcome matches the fixture's model.
  `validate` also regenerates each fixture from its seed and parameters and refuses a digest that
  doesn't match.

The record's schema and the overhead fixture's unit graph schema are tracked in `bench/schema/`.
[Contributing](../contributing.md#the-benchmark-harness) has the commands.

## Out of scope

| Excluded | Why |
| --- | --- |
| Shipping a patched compiler | Shikumi works on unmodified toolchains, using their internals only from outside |
| Reimplementing the Nix evaluator | the host's evaluator is the only one that reads a repository's Nix |
| Content-addressed derivations, dynamic derivations, recursive Nix, import-from-derivation | not shared by all three Nix implementations |
| Windows | not a target platform |
| Repository-specific tools: doc tools, docs layouts, scratch policies, licence-header rules, leases | they're declarations a repository makes |
| Depending on an external run queue | a lease, if Shikumi needs one, is its own concept |
