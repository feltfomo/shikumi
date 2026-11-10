# Shikumi architecture

This page says how Shikumi is put together: who owns what, how a build and a shell entry flow, and
which invariants hold. [The capability page](../reference/capabilities.md) says what Shikumi provides.

Most of the product isn't built yet. Everything here is an accepted target unless it says it's current,
and the sections marked **open** are mechanisms still being chosen, each with what decides it. What
exists today is the repository's foundation (the gate, its checks in `tools/repo-check/`, and
[the benchmark harness](#the-benchmark-harness)) and the base the core builds on: the path computation
of [derivation synthesis](#derivation-synthesis), both implementations of
[the store transport](#store-transport), the re-addressing and rooting that
[early cutoff](#early-cutoff) and [roots](#caches-and-roots) rest on, the per-user state database, the
records, confirmation and push path of [provenance](#provenance), [execution](#execution): the
action record, the dataflow scheduler, both executors and the build trace, and the Rust
[language backend](#language-backends). Those are current.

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

## The declaration layer

- **Entry point.** `shikumi.lib.compose { root; manifest; }` is pure: it reads the manifest, imports
  each listed project's declaration, and returns the registry document, the toolchain context and the
  shell environments. nix-unit tests call it directly, with no CLI.
- **Schema and validation.** Project declarations are user-authored modules in devenv's shape, so the
  declaration layer is a module-system consumer, the case [the Nix style guide](../reference/nix-style.md#the-module-system)
  reserves the module system for. Shikumi's own internal settings stay plain schemas. The schema is a
  Nix module set with real required options. Validation runs one pass over every project and returns
  diagnostics with option paths and defining files. The module system handles hundreds of records;
  nothing per compile unit goes through it.
- **Toolchain context.** The store paths and settings a backend needs to write `.drv` files: compiler,
  linker and builder paths, base environment, system and flags. It's small and changes only when the
  lock or a declaration changes.
- **No builds during evaluation.** Nothing in the layer forces a derivation output.

The API keeps devenv's flat shape. Lexicon is a reference for how factories bind declarations, not a
dependency.

## The core

One process per command. One Tokio runtime per process. CPU work such as hashing and scanning runs on
the data-parallel pool or the blocking pool and never on the runtime's workers. Every task belongs to
the command that started it and is cancelled with it; Ctrl-C stops outstanding builds through the
transport before the process exits.

**Current:** the engine, `shikumi-engine` in `crates/engine/`, owns a build's concurrency and
cancellation. One build-slot semaphore bounds how many units run at once, whichever executor runs
them; the daemon's `max-jobs` is counted per connection, so it never does. Each unit is a task in
one set owned by the build, so dropping the build's future aborts every unit: a sandboxed program
dies with its whole process tree, and the transport's connections close, which makes the daemon stop
their builds and drop their temporary roots. `interruptible` drops the build on Ctrl-C.

### Context cache

The core evaluates the toolchain context through the host's Nix CLI and caches the result.

- **The evaluation can read only what the key hashed.** The keyed file set is the lock, Shikumi's own
  Nix sources, and every tracked `.nix` file inside the manifest's project directories and the
  catalog. The core copies exactly that set into the store with a filtered `builtins.path` and
  evaluates from the copy. An import from outside the set, or of an untracked file, fails loudly and
  names the file. So the key is exact by construction, and the set is also the declared list of what
  declarations may import. Evaluating from a store copy also keeps the evaluator away from sockets and
  FIFOs in the checkout.
- **The key also covers the evaluator:** its implementation and version, the system, `NIX_PATH`, and
  the experimental features and settings that change evaluation.
- **No flake entry.** Evaluating a flake copies the whole source tree into the store on CppNix and
  Lix, which costs seconds per miss on a large repository. The layer has a plain entry point instead,
  and the lock's toolchain pins are fetched as fixed-output sources by hash.
- **Cheap hits.** A stat cache (size, mtime, ctime, inode) per keyed file means a hit rehashes only
  files whose stat changed, the way Git and devenv keep this cheap. A hit then costs one
  `git ls-files` plus a stat per keyed file, which is what the 0.2 s shell-entry target rests on. The
  target is measured on a large generated repository, not only on the fixtures.

### Language backends

A backend is a Rust component compiled into the core. There's no dynamic plugin ABI in the first
version. Each backend owns:

- **Discovery.** Finding units and their inputs. For C that's `clang-scan-deps` on the host with a
  two-level cache: explicit inputs, then the recorded discovered inputs, re-checked by content, the
  scheme ccache, Zig and Buck2 use. For Rust it's `cargo metadata` for crates, the resolved features
  and the lock, never `cargo build`. The sandboxed build checks the discovered inputs, so a stale cache
  entry fails loudly.
- **Actions.** For each stage, a unit's command, its declared inputs as content-addressed store paths,
  its toolchain context and its reproducibility flags (`-ffile-prefix-map`, `--remap-path-prefix`,
  `--remap-path-scope=all`, stable `-C metadata`, deterministic jar ordering).
- **IDE metadata.** `compile_commands.json`, `rust-project.json` or the JVM project model.

The cut points each backend uses are on [the capability page](../reference/capabilities.md#languages).

**Current:** the Rust backend, `shikumi-rust` in `crates/rust/`, and the program every Rust unit runs
under either executor, `shikumi-rust-builder` in `crates/rust-builder/`. The builder is an input of
every Rust unit, so it's built from its own files and libc alone, and a change elsewhere in Shikumi
leaves every unit's identity as it was.

- **Graph.** The units are the ones `cargo test --no-run --workspace` would build, from Cargo's
  unit graph (`--unit-graph`): each unit's target, mode, profile, features and dependencies, as
  Cargo's own resolver gives them, a package used by build scripts and by the code built twice where
  Cargo would. Doctests, which rustdoc runs, aren't units. `cargo metadata` gives the packages'
  facts and `Cargo.lock` the registry checksums. The graph is an unstable Cargo output, read at
  version 1 and refused at any other. RUSTC_BOOTSTRAP appears in one place, the planning cargo, and
  only when that cargo refuses `-Z` without it; no unit is ever given it. That cargo's rustc is then
  the builder standing in for it without the variable, so the cfg Cargo resolves target-specific
  dependencies against is the one a stable build sees.
- **Sources.** A crates.io crate is a fixed-output derivation that downloads its `.crate` by its
  checksum, unpacked by a unit. Any other package is read from disk and added by content, laid out from
  the workspace's root with only its own files and those it includes from outside its directory by a
  literal path. A checkout's location never reaches a unit, and a test's `CARGO_MANIFEST_DIR/../..`
  lands where it does in the checkout.
- **Units.** A library is a metadata unit and a codegen unit running the same rustc command, which
  the builder stops at the `.rmeta` for the metadata unit, so both give one crate hash. A library
  compiles against the metadata of every library it reaches; whatever links reads rlibs. A proc
  macro, a build script's compile and its run, and each workspace member's binaries and tests are
  units of their own. The owned sandbox runs a library's two units as [one process](#execution).
- **Flags.** `-C metadata` is a hash of the package's name, version, origin, features, compiler and
  its dependencies' hashes. The source's store path is remapped to its place relative to the
  workspace's root, with `--remap-path-scope=all`.
- **Build scripts** run under the builder, which records what they printed with their own output's
  path as a token, since a re-addressed output can't name its own path, and hands each dependent's
  script the `DEP_` variables Cargo would.
- **rust-project.json** comes from a finished build: a member's crate roots are its files on disk,
  every other crate's are in the store, and each build script's `OUT_DIR`, cfgs and variables and
  each proc macro's library come from the build's outputs.

### Rust below the crate

Dev builds reuse work inside a crate through store-seeded incremental state, on plain stable rustc,
Linux first. Each crate builds with Cargo's codegen-unit count and links with wild. There's no codegen
driver.

- **Warm state is trusted input.** A unit starts from a snapshot of an earlier session, which changes
  how fast it builds. rustc doesn't verify its incremental cache, so a wrong snapshot can change what
  it produces. Only Shikumi produces snapshots, and one is shareable only when a sandboxed build
  produced it from an empty start. Warm state never crosses into a unit's declared inputs.
- **Output families.** Warm-built outputs are asserted under [the provenance rule](#provenance), and
  confirmed only within their output family: the same flags, incremental mode included. Above
  opt-level 0, warm and cold builds legitimately differ, because of rustc's incremental ThinLTO, so
  families never confirm each other.
- **Finding a snapshot.** A snapshot is keyed by the crate's identity plus the toolchain's store path,
  the target, the output family's flags, the resolved features and cfgs, and the environment
  variables the crate's dep-info says it read. A different value for any of them is a miss.
- **Publishing a snapshot.** Snapshots are content-addressed store paths. One is published only once
  its build finished, and recorded in [the state database](#caches-and-roots) in a transaction.
- **macOS.** Seeding needs the session at a fixed path, which only the Linux sandbox gives. macOS has
  no mechanism for one, so it builds Rust per crate and reports seeding as not supported.
- **Cutoff by fingerprint.** Byte-identical outputs aren't the only cutoff signal. The JVM backend can
  key downstream compiles on an ABI jar's hash, and upstream rustc's planned public-API hash keys
  dependents on the interface. The core keeps one memo table for these. Its entries are owned by the
  backend that defines the fingerprint, and each carries the backend's **load-compatibility
  condition**: when a reused output is still accepted by whatever consumes it. Reused outputs are
  asserted under the provenance rule.
  - Across crates, Rust reuse is off. rustc records each dependency's crate hash (SVH) in a
    dependent's metadata and refuses a dependent built against a different one. Reuse turns on only
    once rustc records the public-API hash there instead. The failing case is run to confirm the
    check before anything relies on it.
  - [Early cutoff](#early-cutoff)'s re-addressing is the case where the fingerprint is the output's
    own bytes.

### Derivation synthesis

The core writes ATerm `.drv` files itself and computes their paths. It never asks the evaluator to
generate per-unit derivations. A one-file edit writes O(affected units) `.drv` files.

- Unit derivations are input-addressed. Their `inputSrcs` are content-addressed store paths only:
  sources, and the re-addressed outputs of upstream units. Their `inputDrvs` are the toolchain context
  derivations, which rarely change.
- Unit builders aren't stdenv. stdenv derives `-frandom-seed` from `$out`, so it changes on every
  edit, and its setup cost adds to the overhead of every derivation. Shikumi ships minimal builders of
  its own.
- **Invariant:** the computed `.drv` path matches what each implementation computes, bit for bit. A
  conformance test against CppNix, Determinate Nix and Lix guards it.

**Current:** the `shikumi-derivation` crate, in `crates/derivation/`, is the one place Shikumi
computes a store path. It models input-addressed and fixed-output derivations, writes their ATerm,
and computes the hash modulo, the output paths, fixed-output paths (flat and recursive sha256) and the
`.drv` file's text-addressed path. It also serializes NARs and computes the content-addressed path of
a source from its NAR hash, name and references, refusing a self-reference. The store transport and
the conformance harness take paths from it and never derive one. The `conformance-*` gate checks
compare it with CppNix 2.35.3, Determinate Nix 3.24.2 and Lix 2.95.4 and 2.96.0, each in a NixOS VM,
as [the capability page](../reference/capabilities.md#store-conformance) lists.

It refuses what not every implementation handles the same way: environment variable `__json`, which
CppNix reserves for structured attributes; a system string holding a quote or a backslash, which
every implementation writes into the `.drv` unescaped; and a NUL byte anywhere a builder would see
it, which Lix refuses to build and CppNix cuts short.

### Early cutoff

Lix removed content-addressed derivations, and CppNix and Determinate Nix still mark them
experimental, so Shikumi does early cutoff itself.

1. A unit builds.
2. The core reads its NAR hash and references from the daemon and computes the content-addressed path
   for those bytes locally, with the same conformance-tested path code. If that path is already
   valid, nothing is transferred. Only new bytes are copied in, which is exactly when the downstream
   rebuild costs more anyway.
3. Downstream units name that path. Identical bytes give an identical downstream `.drv`, whose output
   is already valid, so nothing rebuilds.

Cutoff is only as good as the backends' reproducibility, so every backend has a determinism check
that builds a unit twice in separate sandboxes and compares the bytes.

**Current:** step 2 is `readdress` in the `shikumi-outputs` crate, in `crates/outputs/`, the one owner
of re-addressing. It works over either transport: one path-info query and one validity query for a
whole batch, then one add carrying only the NARs whose address isn't valid, each streamed from the
daemon back into it. It reports the NAR bytes it sent per output, so a cutoff is measured rather than
assumed. The conformance checks build a unit, re-address it, rebuild it with a changed derivation and
the same bytes, and check that the second re-add sent nothing and the dependent's `.drv` and output
were already there; a changed output has to give a new dependent. The derivation executor
re-addresses every unit it builds; the owned sandbox adds its outputs at their content-addressed path
directly.

**No self-references.** A content-addressed source path can't reference itself, so a re-addressed
unit output must contain no reference to its own store path. `readdress` refuses such an output
before adding anything, naming it. Each backend's determinism check also
scans the output for its own path. Units whose output has to reference itself, such as a shared
library with a RUNPATH to itself or a wrapper script, are leaves that aren't re-addressed. They need
no cutoff, because nothing in the graph depends on their bytes.

**Dataflow, not barriers.** A downstream `.drv` can only be written once its inputs are re-addressed,
so the scheduler starts each unit as soon as its own inputs are ready, never waiting for a level of
the graph. The latency floor of an edit is then the depth of the edited path times one step's
overhead: the derivation's fixed cost, the re-add, and a validity query. That floor is measured as a
curve over depth.

**Current:** a backend hands the engine a plan, its units and which units each reads, and makes a
unit's action once the engine gives it the outputs of the unit's inputs. A build then runs in three
steps:

1. The walk goes through the plan a wave at a time: the units whose inputs the action index
   already names have their actions and derivations made side by side on the data-parallel pool,
   and the wave is looked up in the index in one read.
2. One hold over everything the walk found. A unit whose output is still valid, with all its inputs
   valid too, is reused, so a no-op build asks the store one question.
3. The rest run as dataflow, each unit a task that starts once its own inputs are done. It looks
   itself up again first, since an input it waited for may have given the bytes it had before, which
   is early cutoff, and takes a build slot only to run.

### Provenance

Some mechanisms put an output in front of a consumer without a Nix sandbox having produced it from the
unit's declared inputs: warm state, reuse through the fingerprint memo, and Shikumi running the
compiler itself. Nix can't tell such an output from a real one, because an input-addressed path is
accepted from whoever registers it first, and a binary cache then hands it to everyone.

So every output carries a provenance, owned by the core:

- **Built:** a sandboxed derivation produced it from its declared inputs.
- **Asserted:** Shikumi produced or reused it some other way.

An asserted output is local only. It's never pushed to a shared cache, and never re-addressed into a
downstream input that gets pushed, until a sandboxed build confirms its bytes. The push path enforces
that. CI and the push path build cold under the sandbox, so shared caches hold only built outputs. On
a developer machine, asserted outputs are bounded by a periodic cold rebuild of the units they cover.

An output a sandbox built from an asserted input rests on unconfirmed bytes, so it's recorded asserted
too. Whoever produces an output records it before registering it in the store, since a valid output
without a record is one the push path can't vouch for.

**Current:** the records and the refusal.

- **Records.** Each output's provenance, the NAR hash it had, the output family it was produced in
  and its non-redistributable mark are a row in [the state database](#caches-and-roots), owned by
  `shikumi-state` in `crates/state/`. A record only moves towards built and towards marked, and
  built bytes vouch for an asserted record only in its own family, even when a merge brings them.
  Re-addressing carries an output's record to its content-addressed path.
- **Confirmation.** The engine builds the action that asserted an output as its derivation, in the
  action's own family, and compares the bytes with the record before re-adding them. The same bytes
  make the output built; other bytes leave it asserted and point the action index at the built
  output; an action in another family is refused before anything is built.
- **The push path**, `shikumi-push` in `crates/push/`, is the one way to a shared cache. It walks the
  runtime closure of what it pushes and the direct inputs of the derivations that built it, and
  refuses, uploading nothing, when a pushed path has no record, when anything it reached is asserted,
  or when the cache is public and anything is marked. A path without a record that it only reached,
  such as a toolchain, passes. It uploads to a local file binary cache, through the same writer the
  CLI transport adds sources with; substitution and signing are targets.

### Execution

Two executors run the same action records, and a backend never knows which executor ran an action.
An action is a unit's program with its arguments and environment, its declared inputs as store
paths, the output family its flags put it in, and whether it compiles or links; it writes one output,
`out`. It defines its own derivation, and that derivation's path is the action's identity, which the
action index keys on.

| Executor | Runs | Its outputs |
| --- | --- | --- |
| The owned sandbox | the developer's edit loop | asserted |
| One derivation per unit, over the daemon socket | confirmation of asserted outputs, CI, the push path, remote builders | built |

- **The owned sandbox.** Shikumi runs the program itself in an unprivileged namespace sandbox and
  adds the output to the store by content. Seeding a Rust unit's incremental session there is a
  target.
- **Its invariant:** a unit sees only its declared inputs. On Linux each run gets its own user,
  mount, PID, network, IPC and UTS namespaces. Its store directory is a fresh directory of the run's
  own, with the closure of its declared inputs bound into it read-only, every mount below them
  included, and the program writes its output there. Descriptors it would inherit are closed at its
  exec, and killing the run kills its PID namespace, so nothing it forked outlives it. It needs Linux
  5.12 or later. macOS has no per-unit sandbox, since no Seatbelt profile provides one, so there
  every unit runs as a derivation.
- **What the program sees** is what a daemon's Linux sandbox shows the action's derivation's
  builder: the same arguments and environment with the output at the derivation's own output path,
  `/build` as its working directory, uid 1000 and gid 100, `localhost`, and the daemon's `/etc`
  files. Its supplementary groups are the one difference: a daemon's builder has none, and an
  unprivileged sandbox can't drop its caller's, since mapping a group needs `setgroups` denied.
  The jobserver in `CARGO_MAKEFLAGS` is the other, which decides how many threads a program runs,
  never what it writes. The model is one definition in `shikumi-action`, read from CppNix 2.35.3 and
  Lix 2.95.4 and 2.96.0. The conformance checks compare what a program sees under both executors on every
  implementation.
- **Availability.** Unprivileged user namespaces aren't everywhere. Ubuntu 24.04 and later restrict
  them through AppArmor by default (`kernel.apparmor_restrict_unprivileged_userns = 1`; 23.10
  shipped it at 0): the namespace is made, but every capability in it is denied. Debian's
  `kernel.unprivileged_userns_clone = 0` and `user.max_user_namespaces = 0` refuse the namespace
  itself. So the engine probes before it relies on the sandbox, by setting one up the way every run
  does. When it can't start, every unit runs as a derivation, and the engine says which setting
  stopped it and what would lift it, or, when the probe failed before any namespace was tried, that
  no setting is to blame.
- **One derivation per unit** is the sandboxed build that makes an output built, and the only kind a
  shared cache or a remote builder sees. Its output is built unless one of its inputs is asserted.
  Batched derivations aren't built.
- **Transport.** Both go through the worker protocol over the local daemon's socket by default. The
  CLI is the conformance oracle. The owned sandbox binds its inputs from this machine's store, so it
  runs against a local daemon only.

**Current:** the action record is `shikumi-action` in `crates/action/`, the sandbox `shikumi-sandbox`
in `crates/sandbox/`, and the scheduler, both executors and confirmation `shikumi-engine` in
`crates/engine/`. An owned unit's dependents bind its output from where it was written while an adder
beside the schedule records it and adds it to the store, so no unit waits for the store or the
database's commit. A run's directory goes once its output is in the store and no running unit binds
it, so a build's disk holds what its units in flight need. Each path's references are asked of the
store once, by whichever unit needs them first, and kept; a unit's closure is walked over them from
its inputs when it starts, with units walking side by side. Every build can record a
[trace](#contracts) of where its time went.

**Fused pairs.** A backend can pair a metadata unit with its codegen unit when the codegen unit's
program writes, part way through, exactly what the metadata unit's would. The owned sandbox then
runs the pair as one process: the metadata unit is done once the program says its file is written,
which is copied out while the process goes on, and its dependents start then. The engine checks every
pair once, with the plan: a codegen unit may read only what its metadata unit reads, never its
metadata unit's own output. The pair's two tasks start together and settle which runs. When both
have to, the codegen unit's task runs the process and holds its one build slot until the process
exits, so dropping the build stops the process whichever unit is done. When one side's output is
reused, the other runs alone, and the trace says for every unit whether it ran fused. One derivation
per unit always runs the two apart, and an asserted metadata output is confirmed on its own bytes.

**One jobserver.** The owned sandbox's programs and their threads share one pool of tokens, a token
per core, as Cargo and its rustc processes share theirs. Each program takes a token before it starts
and rustc takes one for each codegen thread beyond its own. The pool is a named FIFO, GNU make's
`fifo:` jobserver, bound into every run and named in `CARGO_MAKEFLAGS`. A daemon's builder isn't
given it, and the Rust builder makes one from `NIX_BUILD_CORES` there instead, so a derivation's
threads stay within the daemon's `cores`.

The choice rests on the overhead fixture's numbers. The owned sandbox adds 0.64 to 0.90 ms per unit and
1.2 to 1.8 ms per graph level, against 33 to 75 ms per level for one derivation per unit. The rest of
the gap on an edit to a crate many others depend on is pipelining, which fused pairs give: a crate's
dependents start on its metadata while its codegen runs.

### Store transport

All daemon access goes through one trait, `StoreTransport` in `crates/transport/`, with two
implementations; the trait and both are current. Every operation takes a batch and is async, so one
runtime can drive builds, queries and adds side by side: adding `.drv` files, adding
content-addressed sources, building outputs, querying validity and path info, and registering roots.
Reading a valid path's NAR is the one per-path operation, because both the CLI and the protocol
stream one NAR at a time. A NAR is streamed both ways, so memory holds what's in flight rather than
the batch, and a NAR reader opens nothing until it's read, so a batch of them holds one connection at
a time. A NAR read from the store is held to the size and hash the daemon recorded, hashed a batch at
a time on the data-parallel pool rather than on the runtime's thread that reads it.

- **Worker protocol.** `WorkerStore`, over the local daemon's unix socket or `ssh-ng`, which runs
  `nix-daemon --stdio` on the far side as Nix's own client does. It offers protocol 1.37 and speaks
  what the daemon answers: 1.37 with CppNix and Determinate Nix, and 1.35 with Lix, which froze the
  protocol at the Nix 2.18 level. It's how the core talks to the daemon.
  - `.drv` files and sources go in one `AddMultipleToStore` stream per batch, references first, each
    with its content address, so the daemon re-derives every path it's sent. While one source's NAR
    streams, the next ones are opened, so a batch of small re-added outputs doesn't pay a round trip
    each in series. Validity and builds
    are one request per batch. Path info has no batched request, so a batch's requests are written
    back to back while the replies are read. A large batch of either is split across the
    connections the pool has open, and onto new ones only when it's large enough to win back their
    handshakes, which an edit's few hundred paths never are. Each cost grows linearly with its
    batch.
  - It owns its connections: two bounded pools of long-lived ones, one for operations and one for
    NAR reads, so an add whose sources are NARs read from the same store can't wait on itself. The
    store opens three connections side by side as it connects, two for operations and one for NAR
    reads, so neither a build's hold, which keeps an operations connection for itself, nor its
    first add or re-add pays a handshake, which on Lix is also a fresh daemon process. A connection
    is reused only after an operation finished cleanly. An error, or a dropped future, closes it,
    and the daemon interrupts whatever it was doing for that connection, a running build
    included. A daemon error comes back in the daemon's words with its last log lines.
- **CLI.** `CliStore` always works and serves as the conformance oracle. `.drv` files go through
  `nix derivation add` in the JSON dialect of the implementation on the PATH, each starting as soon as
  its own inputs are added, and each implementation checks the output paths it's given against its
  own. Sources go through a throwaway local binary cache whose `.narinfo` carries the references and
  the content address, and `nix copy --from`; no other CLI command adds a path with references.
  Builds, validity and path info use `nix-store` with many paths per invocation, NARs come from
  `nix-store --dump`, and roots from `nix-store --realise --add-root`.

Lix plans to replace the legacy protocol with Cap'n Proto RPC once that's stable. When it does, that
becomes a third implementation of the same trait. The core owns global concurrency: a pool of
long-lived connections and one build-slot semaphore. It doesn't rely on the daemon's `max-jobs`, which
is counted per connection.

**Trust.** Shikumi works as an untrusted daemon user. Adding `.drv` files, building them, adding
content-addressed paths with references, reading NARs, registering indirect roots and collecting
garbage all work untrusted, and the conformance checks prove each with an untrusted test user on every
implementation, through both transports and over `ssh-ng`, where the far side's user is untrusted
too. A path whose content address doesn't reproduce it is refused on every implementation: the daemon
checks it for an add through the worker protocol, and `nix copy` refuses one without references before
it reaches the daemon. Shikumi never sends a derivation whole for the daemon to build, which every
implementation refuses for an input-addressed one from an untrusted client; it adds the `.drv` and
builds that. [The capability page](../reference/capabilities.md#store-conformance) lists each
implementation's answers. Two things need the machine's admin, and the core detects and reports each
instead of failing silently:

- **Substitution** from a Shikumi cache needs the cache in `trusted-substituters` and its key in
  `trusted-public-keys`.
- **Remote builders** need input-addressed inputs that don't verify themselves (toolchain context
  outputs, Shikumi's builders, locally built tools) to be signed. Shikumi signs them with a key the
  remote's admin adds to `trusted-public-keys`. Content-addressed and fixed-output paths need no
  signature.

### Caches and roots

- **Action index.** A Shikumi-level index of which unit outputs are known to exist locally and in each
  binary cache, so the core asks a cache only for paths it expects to find. A cache can publish one
  manifest per commit, so a fresh worktree fetches one manifest and then targeted NARs. **Current:**
  the local index, a row per action's derivation naming the content-addressed output it gave,
  whichever executor ran it, in the state database. It's a hint: what decides is a hold. A row whose
  output the store has lost goes at the warm manifest's next refresh. The cache side is a
  target.
- **GC roots.** Each build writes one manifest whose references are every live unit output and
  `.drv`. The worktree roots it at `.shikumi/roots/`, beside a bounded number of previous generations.
  A deleted worktree leaves a dangling root, which the next GC drops along with whatever only it held.
  **Current**, in `shikumi-outputs`:
  - A manifest is a content-addressed path listing the paths it names and referring to them. A set
    larger than 4096 paths is a tree of manifests split by the paths' hash characters. A path's place
    depends only on its own hash, so a build that changes a few outputs re-adds the few manifests above
    them and finds the rest valid.
  - `Generations` keeps a directory's newest generations, numbered, each a plain link to its
    manifest. The directory registers one indirect root, `root`, on a manifest naming the kept
    generations' manifests. The daemon's collector walks each root's closure on its own, so one root
    per generation would walk every output they share once per generation; one root walks the union
    once.
  - Writers take the directory's lock file. Every link appears by a rename, and the new `root`
    replaces the old one before an older generation's link goes, so the directory always roots a
    whole set of generations.
  - The link is on the daemon's machine, so a root goes through the local daemon only, and the
    `ssh-ng` transport refuses it.
  - Every check whose answer decides what's reused, named or rooted is a hold, not a bare validity
    query: the transport takes the daemon's temporary roots on the paths, on a connection kept for
    the hold, and then asks which are valid. A path found valid stays valid until the caller drops
    the hold, whoever collects meanwhile. A hold grows: a build puts every check it makes into one,
    rooting its outputs included, on one connection, which the hold takes from the pool's idle ones
    or opens on its first check, so it pays at most one handshake however many it makes. Checks
    made at once go to the daemon together, as one request, so a thousand units finding index hits
    at once wait for a few round trips, not a thousand in turn. Building a manifest tree, writing a
    generation, refreshing the warm manifest, re-addressing and pushing each hold what they found
    until they've added, rooted or uploaded it. A path about to be produced is held before it
    exists: one derivation per unit holds a unit's `.drv` and its output before adding the one and
    building the other, so each stays held whichever connection or process adds, builds or reads it.
    The CLI transport keeps no connection between commands, so a hold keeps a process instead,
    `nix-store --serve --write`, whose serve protocol takes a temporary root on every path it's asked
    about, valid or not yet, and keeps it until the process exits. It exits with its holder, killed or
    not, once its input closes.
- **Eviction.** Nix GC has no notion of least recently used, so Shikumi keeps a warm manifest of
  recently hit outputs with its own last-used times, shared by every worktree, and leaves the rest to
  the daemon's GC. **Current:** `WarmManifest` in `shikumi-outputs`. A hit writes the last-used time
  to the state database. A refresh drops what expired and what the store doesn't hold, and roots
  the rest as one generation in the user's state directory, so what expired is collectable as soon as
  it's written. The same refresh retires the action index: it asks the store about the warm outputs
  and every action row's output in one batched check under one hold, and drops the warm rows and
  action rows whose output is gone in one transaction. Action outputs it finds valid stay in the
  index but aren't rooted, since only a hit makes an output warm. The scheduler that hits and
  refreshes it isn't built.
- **Non-redistributable marks** travel with an output, and the push path refuses to upload a marked
  path to a public cache. They're current, in the same record as provenance.
- **One owner for shared state.** Commands run concurrently: two builds in two worktrees, or a build
  beside a format. The action index, provenance records, the warm manifest with its last-used times,
  the memo table and the format cache live in one per-user state database that every command writes
  through transactions, so the database is their single owner. Each worktree's root generations are
  written by atomic rename under a per-worktree lock. The database's schema is versioned, with
  migrations, as [Contracts](#contracts) explains. **Current:** `shikumi-state` owns the file,
  `state.sqlite` under `$XDG_STATE_HOME/shikumi`, and is the only code that opens it. It holds
  provenance records, the local action index and the warm manifest's times.
  - It's SQLite in WAL mode, so reads run beside a write. Every write transaction starts with
    `BEGIN IMMEDIATE`, taking the write lock before it reads, so two commands can't both read a
    value and lose one's update. A transaction that finds another command holding the lock waits
    for it.
  - Commits are synchronous to the disk, since a lost provenance record would leave an asserted output
    unrecorded.
  - A process's writes have one owner, its committer: a thread with its own connection that takes
    every write queued for it into one transaction, each under a savepoint, and answers each caller
    once that transaction has committed. A write that fails rolls back alone. A wide build's units
    finish by the thousand, so their records share a few commits rather than each paying an fsync
    in turn behind the lock, and the lock is only ever contended between processes. The queue is
    bounded, and the committer ends with the database, after answering what's queued.
  - Reads run on Tokio's blocking pool, never on the runtime's workers, and no more at once than
    the connections the database keeps open for them, so a wide build's thousand lookups queue for
    a connection rather than each opening one.
  - A migration runs under the write lock, and a database from a newer Shikumi is refused.

### Environment features

Each has one owner in the core, and each reads the registry document rather than its own copy:

- **Task engine.** Verbs, steps, `after` and `afterVerbs`, resource classes, checkout locks,
  requirement tags, the lease hook, soft edges for advisory pre-run services, and cached steps as
  derivations. Ordering and selection are different relations in its graph.
- **Service manager.** Per worktree, independent of the shell. See [the next section](#service-supervisor).
- **Hook installer.** Writes, retires and reports its own shims under the worktree's hooks path, and
  dispatches staged files to exactly one format and one lint scope each.
- **Format multiplexer.** One formatter per file, scoped per project, with a content-keyed cache shared
  across worktrees. Whether it wraps treefmt or is Shikumi's own is **open**.
- **Shell activation.** Builds the environment from the cached context, replaces PATH, and emits the
  activation for bash, zsh or fish.
- **Query and trace.** The affected query, dependencies, reverse dependencies and "why did this
  rebuild", plus build traces with time by phase.

### Service supervisor

A background service runs under a per-worktree Shikumi supervisor process, which owns every service's
process group, readiness, logs, restart policy and shutdown. The supervisor lives exactly as long as
at least one service in its worktree does, and exits when the last stops. Shikumi uses its own
supervisor rather than systemd `--user` or launchd, because not every Linux runs systemd and one
implementation behaves the same on every platform.

Its lifetime rules, each with a test that drives it:

- **Supervisor death.** Per-worktree state records each service's pid, process group and start time,
  so a reused pid isn't mistaken for a live service. If the supervisor dies, the next command adopts
  or stops the orphaned services before anything starts. Test: kill -9 the supervisor, start the
  service, get exactly one instance.
- **No exit race.** One per-worktree lock decides supervisor lifetime. The supervisor exits only while
  holding it with zero services, and a client that finds no live supervisor under the lock starts one.
  Test: start and stop in a tight loop from two processes, never two supervisors and never a lost
  start.
- **Worktree removal.** A supervisor whose worktree directory is gone stops its services and exits.
  Test: `git worktree remove` with a service running.
- **Version skew.** The control protocol carries a version. A CLI that finds a supervisor on another
  version either speaks that version or asks it to hand its services over to the new binary. It never
  sends a command the old one would misread. Test: a newer CLI against an older supervisor.

## Contracts

| Contract | Format | Owner | Readers |
| --- | --- | --- | --- |
| Registry document `shikumi.registry` | JSON with a schema, major and minor version | declaration layer produces it, the core validates it | every step and service, repository tools, the viewer |
| Lock | JSON lines with a schema, one artifact per line, sorted and sharded | core | core, reviewers, grep |
| Build trace | JSON lines with a schema, `trace.schema.json` version 2 | core | benchmarks, profiling tools |
| Cache manifest | JSON with a schema | core | core on other machines |
| Benchmark record | JSON lines with a schema, `record.schema.json` version 4 | benchmark harness | benchmark comparisons, the execution measurement, every backend's speed claims |
| Overhead fixture graph | JSON with a schema, `overhead-units.schema.json` version 1 | benchmark harness | the execution measurement |

A contract changes only through a reviewed design change, by a version bump its schema records. The
two benchmark contracts are current; their schemas are tracked in `bench/schema/`. The build trace is
current too, owned by `shikumi-trace` in `crates/trace/` with its schema beside it: a header line,
then a line per run of a step, timed on the monotonic clock from the trace's start, and a line per
unit saying which executor ran it, and whether as one process with its pair, or that it was reused. Its steps are the same closed set a
benchmark record's buckets name, so a measurement and a trace of the same build agree.

The state database isn't a contract: no other program reads it. It's the core's internal state, with
a versioned schema and migrations so a newer Shikumi opens an older database.

### The benchmark harness

The benchmark harness is a maintained component, the `shikumi-bench` crate in `bench/`, and it's
current. It owns the fixture generators, the native-tool baselines and the two benchmark contracts
above. Every speed claim in Shikumi is measured through it. [The capability page](../reference/capabilities.md#benchmark-fixtures)
says what it provides today.

## Scale

Shikumi is designed for repositories of 100k source files, a few thousand crates and many teams.

- **Edit loop:** O(affected units) `.drv` writes and builds, plus one batched validity query. The
  evaluator isn't in it. Each unit the edit reaches costs an index lookup and, when its output can
  be reused, one more round trip on the build's hold.
- **No-op build:** one read of the action index per wave of the walk and one hold over what it
  names, which is one batched validity query. Synthesizing every unit's derivation for the lookup is
  linear in the plan, spread across the data-parallel pool a wave at a time.
  Target 300 ms or less.
- **Shell entry on a cache hit:** a stat per keyed Nix file, rehashing only changed ones. Target 0.2 s
  or less.
- **Closures:** a build keeps each path's references once, so its table is linear in the paths
  and references its units read. A unit's closure is a walk of those, linear in the closure, and
  the paths each unit binds into the owned sandbox are that many in any case.
- **Store:** one path per unit stage, so millions of small paths over time. GC and SQLite
  registration at that scale are measured before anything depends on them.
- **Roots:** a generation re-adds the manifests above the outputs that changed, about one per 4096
  live paths changed plus the tree's top, and one small manifest over the kept generations. Finding
  which changed hashes every manifest of the tree once, linear in the live set, across the
  data-parallel pool and keeping only their addresses in memory. A hold is a temporary root per
  path, so it's linear in what it holds. A worktree registers one root, so a collection walks its
  kept generations' union once.
- **State database:** a provenance row per output, an action row per unit's derivation and a warm row
  per recently hit output, each looked up or written by its indexed path, so a batch costs what it
  touches. A unit's build records itself in one write, and writes queued together share one
  commit, so the fsyncs a build pays grow with how far its units' finishes are spread, not with
  their count. Expiring the warm set costs what it removes. Refreshing its manifest reads the whole warm
  set and the whole action index, holds their outputs in one batched check and deletes what's gone
  by primary key, so it's linear in warm rows plus action rows and runs in an eviction pass rather
  than on every build.
- **Lock:** linear in the number of artifacts, sharded so concurrent changes rarely conflict.

## Invariants

[The philosophy](../philosophy.md) holds the laws every part keeps, such as using only what all three
Nix implementations share and having one owner per concern. These are the invariants this design's
own mechanisms hold, with the part that holds each and the check that proves it. The checks are
accepted targets like the rest of the page, except those marked current.

| Invariant | Held by | Checked by |
| --- | --- | --- |
| A computed `.drv` path matches each implementation's, bit for bit | [derivation synthesis](#derivation-synthesis) | the `conformance-*` gate checks against CppNix, Determinate Nix and Lix; current |
| Cached outputs are reproducible | [each backend](#early-cutoff) | its determinism check: two sandboxed builds, compared |
| A re-addressed output has no reference to its own store path | [early cutoff](#early-cutoff) | `readdress` refusing it, checked on every implementation; current. Before that, the determinism check's scan for the output's own path |
| A cached output was produced with only its declared inputs visible | the Nix sandbox, or [Shikumi's own](#execution) | the owned sandbox's escape tests in the gate, current; the sandboxed build re-checking [discovered inputs](#language-backends), a target |
| An asserted output is never shared until a sandboxed build confirms it | [provenance](#provenance) | the push path's refusal, checked against every implementation; current |
| Daemon operations work as an untrusted user | [store transport](#store-transport) | a run as an untrusted test user on every implementation, through each transport; current for adding `.drv` files and sources, building, reading NARs, indirect roots and collecting garbage |
| A worktree never has two supervisors or a lost service | [service supervisor](#service-supervisor) | the four lifetime tests |
| No builds during evaluation, no import-from-derivation | [declaration layer](#the-declaration-layer) | no check named yet |
| The registry document holds no store paths and is identical across worktrees of one commit | [declaration layer](#the-declaration-layer) | no check named yet |

The owned sandbox's escape tests read undeclared files and store paths from inside it, and attack
its mounts, descriptors, network and process tree.
