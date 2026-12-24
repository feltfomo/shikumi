# Language backends and the Rust backend

A backend is a Rust component compiled into the core that finds a language's units and makes their
actions. The Rust backend plans a Cargo workspace from Cargo's own unit graph, cached, and makes
each crate's units from a source per package, read from disk, with libraries named for their unit so
an edit leaves its dependents' inputs where they were.

What it gives you: [the Rust backend](../capabilities/rust-backend.md), and
[languages](../capabilities/languages.md) for the other backends.

## What a backend owns

There's no dynamic plugin ABI. Each backend owns:

- **Discovery.** Finding units and their inputs. For C that's `clang-scan-deps` on the host with a
  two-level cache: explicit inputs, then the recorded discovered inputs, re-checked by content, the
  scheme ccache, Zig and Buck2 use. For Rust it's `cargo metadata` for crates, the resolved features
  and the lock, never `cargo build`. The sandboxed build checks the discovered inputs, so a stale
  cache entry fails loudly.
- **Actions.** For each stage, a unit's command, its declared inputs as content-addressed store
  paths, its toolchain context and its reproducibility flags (`-ffile-prefix-map`,
  `--remap-path-prefix`, `--remap-path-scope=all`, stable `-C metadata`, deterministic jar
  ordering).
- **IDE metadata.** `compile_commands.json`, `rust-project.json` or the JVM project model.

Rust's plan is cached the same way discovery is, keyed on every input Cargo's planning reads and
checked by stat and then by content for what changed. So a no-op build starts no Cargo, and an input
the key can't account for means a re-plan, never a hit.

## The Rust backend

**Current:** the Rust backend, `shikumi-rust` in `crates/rust/`, and the program every Rust unit
runs under either executor, `shikumi-rust-builder` in `crates/rust-builder/`. The builder is an
input of every Rust unit, so it's built from its own files, libc and the workspace crates its
manifest names: `shikumi-closed` and `shikumi-rustc-session`, which it shares with the rest of
Shikumi. Neither takes a dependency.

An edit to either crate moves every Rust unit's identity, as an edit to the builder does. A change
anywhere else in Shikumi leaves every unit's identity as it was. Its libc is fetched from libc's own
entry in `Cargo.lock`, so an edit to any other line of the lock leaves it too. The gate's
`rust-builder-lock` check holds that.

## The command

`shikumi build` is `shikumi_rust::cli`. It limits the data-parallel pool before anything uses it,
and runs the process's one current-thread runtime. It plans, scans the sources and makes the plan
from them while it opens the state database, since none of these needs the store or the others.

A build opens a connection to the local daemon only when something asks the store. In the owned
sandbox that's a source one of its units may list, or a placed program's own, and most builds ask
for neither. A build of derivations asks as its walk finds a unit the action index doesn't know, or
as a [no-op guard](roots-and-state.md#the-no-op-guards) fails.

The engine then adds the sources the store lacks that it has to hold, and builds. It roots what it
built in the workspace's next generation before the build's hold goes, unless the newest generation
already roots exactly that. A build whose last adds hadn't landed when its units were done names its
set and hands the rest to the worktree's ingest owner, which roots it, as
[execution](execution.md#the-generation) says.

Its trace runs from the command's start, so connecting, planning (the plan cache, or Cargo and
rustc), scanning and adding sources, and rooting are spans beside the units'. The toolchain is a
directory of links to store paths, one per name in `TOOLCHAIN_LINKS`, which the flake's
`rust-toolchain` package makes and the `shikumi` package names.

## The plan cache

What Cargo and rustc printed for a plan is kept under `.shikumi/plans/` in the directory of the
manifest it was asked about, one entry per selection, beside its key. A build whose key holds starts
neither.

The key is every input Cargo 1.99.0's and 1.100.0's planning reads, as its source has them:

- the question: Shikumi's own program file, the toolchain's store paths, the selection, the manifest
  and the working directory;
- the caller's variables Cargo, rustc and the loader read, the names `VARIABLES` in
  `crates/rust/src/ask/key.rs` lists;
- the reads: each config file from the working directory up and in Cargo's home, with what they
  include; whether `.git` is in each directory above the manifest, which places the repository whose
  configs' rustflags apply; every manifest Cargo reads, from each path package's directory up to the
  root; the lock; the directories a member glob lists; and the files and directories Cargo tests to
  find a package's targets, Git's or not.

Registry and git packages are keyed by the lock, which fixes their bytes. The question is compared
whole, and each read is checked by its stat, then by its bytes or entries where the stat moved. A
hit costs a stat per read, which grows with the inputs, and reading the entry, whose metadata and
unit graph are parsed as a fresh plan's are, which grows with the units.

The reads are found on every core, a level of manifests at a time, before Cargo starts, and seen
again once it's done. One that changed in between, or in the tick the reading began, isn't kept.
After Cargo answers, every package and target it planned from has to be among the reads.

What the key can't account for is planned every time, and the build says why: a config's `paths`
overrides, a build target, an `@file` in rustflags, a `**` member pattern or no home for Cargo. An
entry is replaced whole by rename, and one of another format or for another program is a miss. A
stale entry would name the wrong units, so the units' own builds don't make it safe; the key does.

## The graph

The units are the ones Cargo would build for the build's target selection, from the selection's own
command asked for its unit graph (`--unit-graph`). `Selection` in `crates/rust/src/lib.rs` is the
one definition of each selection and its command, which the command, the planner and the benchmark
record read. [The capability page](../capabilities/rust-backend.md) lists them, and a test holds its
table to `Selection`.

The graph gives each unit's target, mode, profile, features and dependencies, as Cargo's own
resolver gives them, a package used by build scripts and by the code built twice where Cargo would.
Doctests, which rustdoc runs, aren't units. `cargo metadata` gives the packages' facts and
`Cargo.lock` the registry checksums. The graph is an unstable Cargo output, read at version 1 and
refused at any other.

RUSTC_BOOTSTRAP appears in one place, the planning cargo, which always gets it, and no unit is ever
given it. That cargo's rustc is the builder standing in for it without the variable, so the cfg
Cargo resolves target-specific dependencies against is the one a stable build sees. The planning
cargos and the rustc probes run side by side.

## Sources

Each package is one source in the store, and a unit is reused for the files it read rather than for
its whole source, as [Rust sources](rust-sources.md) says, with the trees the owned sandbox reads an
edited source from.

## Units

A library is a metadata unit and a codegen unit running the same rustc command, which the builder
stops at the `.rmeta` for the metadata unit. One compile of it, from one session or from none, gives
one crate hash. Two runs of it needn't: from rustc 1.100.0 the crate hash is a hash of the encoded
metadata, which carries each source file's content hash (`-Z metadata-crate-hash`, on by default,
`rustc_session/src/options.rs`; `rustc_metadata/src/rmeta/encoder.rs`), and a seeded run can keep
its session's earlier metadata, so a seeded run and one from an empty start can disagree. At 1.99.0
the crate hash didn't cover the files' contents, and the two agree. So a pair is reused only whole,
from one compile, as [cutoff](cutoff.md#pairs-are-reused-whole) says.

A library compiles against the metadata of every library it reaches; whatever links reads rlibs. Its
unit names only its direct libraries, and finds the rest through their [reach nodes](#reach-nodes).

A proc macro, a build script's compile and its run, and each workspace member's binaries, examples,
tests and benches are units of their own, a test or bench as its harness, or as its own program with
`cfg(test)` where its manifest turns the harness off. The owned sandbox runs a
library's two units as [one process](scheduling.md#fused-pairs).

### A unit's cost

A compile weighs its package's source files, counted once per package from its source's listing. So
a crate several times its neighbours' size heads its chain for a [build slot](scheduling.md) rather
than waiting as long as a leaf: its compile time grows with its source. A registry crate's files
aren't known until its unpack runs, so its compiles weigh one, as its unpack, a build script's run
and a node do.

## Flags

`-C metadata` is a hash of the package's name, version, origin, features, compiler and its
dependencies' hashes. A library's is the first hash, of that and then of it with a count, that puts
its [crate id](#crate-ids) below every path package's for a registry or git package, and above
every other's for a path package.

A unit's codegen options are its profile's as the unit graph gives it, after Cargo has applied the
profile's per-package overrides: the opt-level, debug info, the two checks and, where the profile
sets them, the codegen units. A proc macro's compile and its test also get `-C prefer-dynamic`, as
Cargo gives every target built for the host that isn't a build script. The test then links std
dynamically, so its rpath names the sysroot's library directory, which Cargo puts on the path of
the tests it runs. A profile setting at any
other value than Cargo's default, which gives rustc no flag, refuses the plan, naming it, since the
program built wouldn't be Cargo's; `incremental` is left to the [families](#families).

Cargo's unit graph doesn't carry the rustflags a config gives, so the backend reads them itself,
from the configs Cargo reads that are inside the workspace's repository, as Cargo 1.99.0 and
1.100.0 resolve them. A `cfg(...)` table applies by the cfg rustc prints with the flags, so the
flags and that cfg are settled together, as Cargo settles them, and both are kept in the plan
cache. They're every unit's last arguments, so they key its action like any other. Rustflags a plan
would take from outside the repository refuse it instead, since they'd put the caller's machine into
every action; [the capability page](../capabilities/rust-backend.md#rustflags) lists what's applied
and what's refused.

rustc reads a package's source through a link the builder makes at `/build/source`, the
same path under either executor and after every edit, since rustc hashes a source's path into its
incremental session through the remapping. The link's path is remapped to the source's place
relative to the workspace's root, with `--remap-path-scope=all`.

A unit's `CARGO_MANIFEST_DIR` is the package's directory in its source's store path, which is the
same in every checkout of the same files. It holds what a test reads of its package at run time, as
the checkout does under Cargo. An edit moves it, so a session that read it through `env!` is checked
against the next compile's environment with each source's store path compared by its name. rustc
expands `env!` afresh in every session, so the new value reaches the compile.

### Linking

Every link uses lld, on every core: its output is the same bytes whatever its thread count,
which a test links on one thread and on every core to hold. wild's output on several threads differs
from run to run, and wild on one thread links far slower than lld on every core.

lld runs through nixpkgs' bintools wrapper, which sets the dynamic linker and, by default, builds
each link's rpath by starting a `realpath` for every `-L` directory. A link that no build script
names a library, search directory or link argument for, its own or a library's it reaches, can only
take the toolchain's own rpath. The toolchain carries that rpath in its `link-rpath` file, read when
the flake builds it from a probe link of a binary and a proc-macro, which must agree.

The builder gives such a link that rpath itself and turns the wrapper's search off, so the link
starts no `realpath` and comes out the same bytes. A link a build script names something for keeps
the wrapper's search.

## Named libraries

A compile gives rustc each library it reads, in `--extern` for its direct ones and `-L dependency=`
for all of them, at a path named for the library's unit, `.shikumi-<unit>` in the store directory,
never at the library's store path. rustc hashes every dependency's path into each codegen unit of a
crate that links with debug info on, as the dev profile has it: an executable, a dylib, a cdylib or
a staticlib, never an rlib or a proc macro. It reads them through `used_crate_source`, for the gdb
scripts section (`needs_gdb_debug_scripts_section`, `rustc_codegen_llvm/src/debuginfo/gdb.rs`;
`collect_debugger_visualizers_transitive`, `rustc_codegen_ssa/src/base.rs`), and canonicalizes a
crate's location first, the same at 1.99.0 and 1.100.0. So a library rebuilt at a new store path, or
a link to it, would have every binary and test harness downstream compile every codegen unit again.
The conformance case `rust-stable-paths` holds that it doesn't, under each toolchain.

A binary an integration test runs is the exception, and keeps its store path in
`CARGO_BIN_EXE_<name>`. The test runs it after the build, from `.shikumi/bin/` or the `test` verb,
where no named path is bound, and a store path names it wherever the test runs. A rebuilt binary
moves that path, so a test's session compares it by the binary's name, as it does its package's
source in `CARGO_MANIFEST_DIR`. rustc redoes what read the value and keeps the rest, and a rebuilt
binary seeds its tests' sessions. An owned build homes the binary in the cache, so the path names it
only once the test's run has made it valid in the store, as
[execution](execution.md#executables) describes.

The owned sandbox binds the library there read-only, an entry of the store view like its inputs,
which [the owned sandbox](sandbox.md#its-invariant) describes. A daemon's sandbox can't bind, so
under a derivation the builder links each library its action and its nodes name there. It links them
in the store directory the daemon makes for each build and lets the builder's group write; those
runs start empty, so where rustc read a library from decides nothing.

A daemon that doesn't sandbox starts the builder in a directory of its own choosing, over the one
store directory every build shares. There the builder keeps its links to the libraries, the source
and rustc's output in the directory it was given, so no two builds meet at one name.

rustc writes its output into one fixed name there, `.rustc-out`, a link the builder makes to a
directory inside the output, and the builder renames the files into the output, on its own mount.
rustc hashes `--out-dir` as given into its dependency graph, so a session made under one gives none
of its codegen to a compile under another, and a link keeps the name the same while the output's
path changes.

## Reach nodes

A library with libraries below it has two nodes, small files the engine writes rather than runs: one
for what reads its metadata and one for what links it. Each names what a compile reading the library
needs beside it: the library's own direct libraries, as metadata or rlibs, a proc macro's library
either way, and for a link their build script runs, and their nodes in turn.

A unit's action lists its direct libraries, their nodes and, when it links, their runs, so making it
costs what its direct dependencies cost. The builder reads the nodes when it runs and gives rustc
every library they reach, in the order of their units' names.

A node's store path refers to everything it names, so it stands for every library under it. A change
two levels down changes the nodes above it, and with them every action that reads them, as it
changes every crate Cargo rebuilds. A node depends only on what's below its library, so it's ready
before the library's own compile is, and never waits for it.

The engine checks that a node's file names, by store path, exactly what the node refers to, so
nothing it names is outside its closure. It refuses a node naming a node the build doesn't have, or
naming an input by anything but a store name. A name given two libraries by what one compile reads,
its own libraries included, is refused by the engine and the builder alike, rather than shown as
either. A node's file refuses to hold a word it couldn't read back as itself.

A publish to the store sends a node after the nodes it names, as it sends every path after those it
refers to. Under a derivation the engine holds a node before adding it, as it holds every path it
publishes. A derivation's build is given the node's whole closure, which CppNix 2.35.3 and Lix
2.95.4 and 2.96.0 compute from its input sources and bind into the sandbox
(`derivation-building-goal.cc`, `derivation-goal.cc`), as Determinate Nix 3.24.2 does through the
same files.

## Crate ids

rustc picks which upstream crate supplies a generic instance several of them export by the id it
derives from each one's name and `-C metadata`: the lowest supplies (rustc 1.99.0 and 1.100.0
`upstream_monomorphizations_provider`, `rustc_codegen_ssa/src/back/symbol_export.rs`), and its id is
in the instance's symbol. An edit that made a crate stop exporting such an instance, or start, could
move the supplier. Every dependent's codegen units that use it would then compile again, byte for
byte as they were.

Shikumi computes the id as rustc does (`StableCrateId::new`, `rustc_span/src/def_id.rs`):
SipHash-1-3 with zero keys over the crate's name, its `-C metadata` values, whether it's an
executable and the version string `rustc -vV` prints first. It asks with
`RUSTC_OVERRIDE_VERSION_STRING` unset, since that changes what rustc prints and never what it
hashes.

It picks each library's `-C metadata` so a registry or git package's id is in the lower half of the
range and a path package's in the upper. So a registry or git crate that exports an instance
supplies it whatever path packages do. Among path packages the lowest still supplies, so where no
registry crate exports an instance an edit can still move it between them. A crate built at
opt-level 2 or 3 shares no generics, and one at 0, 1, `s` or `z` does (rustc 1.99.0 and 1.100.0
`share_generics`, `rustc_session/src/config.rs`).

The id is rustc's internal one, verified for each toolchain the flake builds with, each with its own
row of pinned ids. A test reads every id that rustc gave the crates it compiles from their symbols
and fails when one isn't the id computed here, and then checks rustc took the instance from the
crate the ids put lowest. Nothing checks the formula at run time, so a toolchain set through
`SHIKUMI_RUST_TOOLCHAIN` whose formula differs builds correctly and loses only the saving.

## What the manifests say

Two things a workspace member's units take from its manifest reach neither Cargo's metadata nor its
unit graph, so they're read from the manifests Cargo read, each parsed once and side by side however
many members inherit the root's table, and kept in the plan cache with what Cargo printed.

- The lint flags Cargo 1.99.0 and 1.100.0 give its units for its `[lints]` table, its own or the
  `[workspace.lints]` it inherits. They come after the codegen options and before the cfgs, where
  Cargo puts them. A package outside the workspace keeps `--cap-lints allow`.
- Which of its targets set `harness = false`. Built as a test, such a target gets `--cfg test` in
  place of `--test`, so its own `main` is the program.

## Families

A path package's compiles keep an incremental session, as Cargo's dev profile does, in the
`rust-dev-incremental` family; registry and git packages build in `rust-dev` without one.
`RustFamily` is the one definition of the two. An incremental compile names its objects with a
random suffix per invocation and lists them in the rlib's `lib.rmeta-link`, so the builder zeroes
the suffix in both, in place: the canonical rlib is the output under either executor.

## Build scripts

Build scripts run under the builder, which records what they printed with their own output's path as
a token, since a re-addressed output can't name its own path. It hands each dependent's script the
`DEP_` variables Cargo would.

A run is done again as Cargo does one again (Cargo 1.99.0 and 1.100.0,
`src/compiler/fingerprint/mod.rs`):

- when it printed `rerun-if` lines, its reads are the declared files, the files under a declared
  directory and the declared variables, and a declared path that's missing never holds, so it runs
  on every build;
- when it printed none, its reads are every file of its package's source.

No run sees `shikumi build`'s own environment: a script's declared variables are what its action
gives it, and what an executor sets itself, such as `HOME`. A declared variable the caller has set
that nothing gives the run is named once in the build's output, by the crate whose script declared
it, and never with its value. Variables projects and toolchains declare don't reach unit builds, a
limitation [the Rust backend's capability page](../capabilities/rust-backend.md#variables) states
with what it waits on.

A run whose output names its source's store path, such as one handing dependents a header directory,
holds the whole source, so it has no reads and runs again for any change to it.

## rust-project.json

rust-project.json comes from a finished build: a member's crate roots are its files on disk, every
other crate's are in the store, and each build script's `OUT_DIR`, cfgs and variables and each proc
macro's library come from the build's outputs.
