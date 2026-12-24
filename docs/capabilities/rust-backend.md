# The Rust backend

A Cargo workspace builds through `shikumi build`, per crate, with the units and features Cargo would
build, and two clean builds from different checkouts give the same bytes. Each unit is rebuilt only
for the files it read, from a source that holds what Git tracks and what its code names.

How it works: [the Rust backend](../architecture/rust-backend.md).

Per crate is the baseline, and [Rust below the crate](rust-incremental.md) caches finer. A workspace
builds from `cargo metadata` and `Cargo.lock`, with Cargo's dev profile as the workspace sets it,
incremental state for path packages, and lld as the linker.

The units are the ones Cargo builds for the selection below, each with the features Cargo builds it
with; doctests aren't built. Every Rust unit reads each library at a path named for the library's
unit, so an edit that rebuilds a library leaves the path every dependent reads it at as it was. A
unit's action names only its direct libraries, so making it costs what its direct dependencies cost.

## Building a Cargo workspace

`shikumi build` builds the workspace a `Cargo.toml` names, through the local daemon, and roots what
it built in the workspace's next generation under `.shikumi/g2/roots/`. It builds with the toolchain
the `shikumi` package ships, or the one `--toolchain` names. `--trace` writes the build's trace and
`--rust-project` its `rust-project.json`.

Shikumi builds with Rust 1.99 and 1.100. The flake makes a toolchain for each, named for its
release: `rust-toolchain-1_99`, the pinned nixpkgs' 1.99, which the `shikumi` package ships and
`rust-toolchain` also names, and `rust-toolchain-1_100`, rust-lang's 1.100.0 release. The Rust
backend's tests and the conformance checks build with both.

Built in the owned sandbox, it returns once its units are done and their outputs are in Shikumi's
cache. The worktree's ingest owner, which it starts, then keeps its runs' sessions, writes the
generation where that changes what the store roots, and lands the cache's outputs on disk. The next
build reads what the last one made from the cache straight away, and `shikumi ingest --wait` waits
for all of it.

It prints each binary and test executable it made, with the package directory Cargo runs a test
from, at its stable place under `.shikumi/bin/`. That place is a link to its output's stable name in
the cache, made only where the place doesn't already name it. The build and its owner each count, in
their log and trace, the work products reused by the sessions they kept.

It selects targets as Cargo does:

| Selection | Builds what this Cargo command builds | Status |
| --- | --- | --- |
| default | `cargo build`: libraries, binaries, build scripts and proc macros | Current |
| `--tests` | `cargo test --no-run`: the default targets, examples and test harnesses | Current |
| `--all-targets` | `cargo build --all-targets`: every target, tests and benches as harnesses | Current |

Running the tests it built belongs to the `test` verb, under
[steps, verbs and tasks](environment.md#steps-verbs-and-tasks). An integration test that runs its
package's binary finds it at the binary's store path, which Shikumi makes valid before it runs the
test. A test started from `.shikumi/bin/` by hand gets no such guarantee, and can find nothing
there, so run tests through Shikumi.

| Capability | Status |
| --- | --- |
| A plan taken from the plan cache when nothing Cargo's planning reads has changed | Current |
| A workspace member's `[lints]`, given to its units as Cargo gives them | Current |
| The dev profile's `opt-level`, `debug`, `debug-assertions`, `overflow-checks` and `codegen-units`, its per-package overrides included, given to each unit as Cargo gives them | Current |
| The dev profile's `lto`, `panic`, `strip`, `split-debuginfo`, `rpath`, `codegen-backend` and Cargo's unstable settings at any value but Cargo's default | Not supported: the plan is refused, naming each setting, its value and a unit that has it |
| The dev profile's `incremental` | Not supported: whether a package keeps incremental state is Shikumi's choice, above, which changes how rustc caches a crate, not the program |
| A test or bench that sets `harness = false`, built as its own program with `cfg(test)` | Current |
| What a unit's compiler printed, such as its warnings, shown with the build | Current |

### Tests that use their checkout

A test that uses its checkout at run time through the manifest path baked in at compile time doesn't
behave as it does under Cargo. That covers a test that writes beside its sources, updates snapshots
or reads files outside its package. Its `CARGO_MANIFEST_DIR` is its package's source in the store,
which is read-only and holds the package's files Git tracks and those its sources name. So a test
that only reads its package's own files finds them.

With `--tests` or `--all-targets`, a test or bench that reads `CARGO_TARGET_TMPDIR` at compile time
fails the build with rustc's "not defined at compile time" error. `shikumi build` without those
flags is unaffected.

### Lints

Each unit of a workspace member takes the lint flags Cargo 1.99.0 and 1.100.0 give it for the
member's `[lints]`, its own or the workspace's it inherits. So a crate Cargo refuses for a denied
lint is refused, naming the lint. A package outside the workspace builds with its lints capped, as
`--cap-lints allow`.

### What a compiler said

A unit that ran prints what its compiler said, its warnings among them, before the build's summary,
whether it ran in the owned sandbox or as a derivation. A unit that was reused prints nothing of it.
A build keeps the end of what a unit in the owned sandbox printed, up to 64 KiB, and the start of
what a derivation's builder did, up to 1 MiB, and says when it left lines of the latter out.

### The plan cache

A build whose plan's inputs all hold starts neither Cargo nor rustc. A workspace whose plan can't be
keyed is planned by Cargo every time, and the build says why on stderr. That's one with a config's
`paths` overrides, a build target set, an `@file` in rustflags or a `**` member pattern. The
[architecture](../architecture/rust-backend.md#the-plan-cache) lists what the key holds.

## What a unit is built from

A package's source, what it holds and when an edit to it rebuilds a unit are on
[Rust sources](rust-sources.md).

| Capability | Status |
| --- | --- |
| A build script run again as Cargo runs it again, by its `rerun-if` lines | Current |
| A shared generic supplied by a registry crate before any path package | Current |
| Variables projects and toolchains declare, given to a unit's build | Limited, waits on declared variables reaching builds |

### Build scripts

| A run that printed | Runs again when |
| --- | --- |
| `rerun-if-changed` or `rerun-if-env-changed` lines | a declared file, a file under a declared directory, or a declared variable changes |
| a declared path that's missing | on every build, as Cargo runs it |
| none | any of its package's files changes |

A declared variable a script reads is one its action gives it, or one the build's executor sets
itself, such as `HOME`. A declared path outside the package's source, such as a system header,
decides nothing. A script reads only what its package's source holds, so a file it reads without
declaring it, outside the package or untracked inside it, isn't there for it.

### Variables

A unit's build never sees `shikumi build`'s own environment. Variables projects and toolchains
declare under `env` don't reach a unit's build: that's limited, waiting on declared variables
reaching builds, which [shells](environment.md#shells) owns.

So a build script sees none of the caller's variables. The build names each one a script declared
that the caller has set, once, with the crate whose script declared it and never its value. When
declared variables reach builds, this reopens.

### Rustflags

Rustflags from the Cargo configs inside the workspace's repository reach every unit's rustc, as
Cargo gives them: the matching `[target.<triple>]` and `[target.'cfg(...)']` tables joined, or else
`build.rustflags`. A build script's run is told of them in `CARGO_ENCODED_RUSTFLAGS`. The
repository is the nearest directory above the workspace's root that holds `.git`, or the workspace's
root when none does.

Rustflags from anywhere else refuse the plan where Cargo would apply them to this build, naming
where they're set and saying to move them into the repository's config. `RUSTFLAGS` and
`CARGO_ENCODED_RUSTFLAGS` always refuse it. From a config above the repository or in Cargo's home,
a matching `[target.<triple>]` or `[target.'cfg(...)']` table refuses it, and `build.rustflags`
does when no target table matches; the `CARGO_TARGET_<triple>_RUSTFLAGS` variable for this build's
target refuses it, and `CARGO_BUILD_RUSTFLAGS` when no target table matches. Rustflags in a config
a repository's config includes, at any depth, refuse it too, and so does a rustflags string merged
with another config's value, which Cargo merges only as lists.

### Generic supplier

Verified for each toolchain the flake makes, 1.99 and 1.100. A toolchain set through
`SHIKUMI_RUST_TOOLCHAIN` whose crate ids rustc derives differently still builds correctly, and an
edit to a path package may then move a shared generic's supplier.
