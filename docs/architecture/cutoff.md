# Derivations and early cutoff

The core writes every unit's `.drv` itself and computes its path, and gives every built output its
content-addressed path, so a rebuilt unit whose bytes didn't change leaves its dependents'
derivations as they were. A build's walk finds each unit's output through the action index, or
through what its program read, before it runs anything.

What it gives you: [derivations and early cutoff](../capabilities/cutoff.md).

## Derivation synthesis

The core writes ATerm `.drv` files itself and computes their paths. It never asks the evaluator to
generate per-unit derivations. A one-file edit writes O(affected units) `.drv` files.

- Unit derivations are input-addressed. Their `inputSrcs` are content-addressed store paths only:
  sources, and the re-addressed outputs of upstream units. Their `inputDrvs` are the toolchain
  context derivations, which rarely change.
- Unit builders aren't stdenv. stdenv derives `-frandom-seed` from `$out`, so it changes on every
  edit, and its setup cost adds to the overhead of every derivation. Shikumi ships minimal builders
  of its own.
- **Invariant:** the computed `.drv` path matches what each implementation computes, bit for bit. A
  conformance test against CppNix, Determinate Nix and Lix guards it.

**Current:** the `shikumi-derivation` crate, in `crates/derivation/`, is the one place Shikumi
computes a store path. It models input-addressed and fixed-output derivations, writes their ATerm,
and computes the hash modulo, the output paths, fixed-output paths (flat and recursive sha256) and
the `.drv` file's text-addressed path.

A derivation's text is written once on the way to its paths. The form with its output paths left out
is what they're hashed from, and filling them in gives the `.drv` itself, or, for one with input
derivations, the form its dependents hash it through. The crate also serializes NARs and computes
the content-addressed path of a source from its NAR hash, name and references, refusing a
self-reference.

The store transport and the conformance harness take paths from it and never derive one. The
`conformance-*` gate checks compare it with CppNix 2.35.3, Determinate Nix 3.24.2 and Lix 2.95.4 and
2.96.0, each in a NixOS VM, as
[the testing capability page](../capabilities/testing.md#store-conformance) lists.

It refuses what not every implementation handles the same way:

- environment variable `__json`, which CppNix reserves for structured attributes;
- a system string holding a quote or a backslash, which every implementation writes into the `.drv`
  unescaped;
- a NUL byte anywhere a builder would see it, which Lix refuses to build and CppNix cuts short.

## Early cutoff

Lix removed content-addressed derivations, and CppNix and Determinate Nix still mark them
experimental, so Shikumi does early cutoff itself.

1. A unit builds.
2. The core reads its NAR hash and references from the daemon and computes the content-addressed
   path for those bytes locally, with the same conformance-tested path code. If that path is already
   valid, nothing is transferred. Only new bytes are copied in, which is exactly when the downstream
   rebuild costs more anyway.
3. Downstream units name that path. Identical bytes give an identical downstream `.drv`, whose
   output is already valid, so nothing rebuilds.

Cutoff is only as good as the backends' reproducibility. A derivation two of whose built runs gave
different bytes gets no cutoff, since its next build gives other bytes again, and it's marked as
[provenance](provenance.md#reproducibility) says. Its unit's trace line and the build's result say
why it got no cutoff or cache hit. A confirmation that finds other bytes compares a built run with
an asserted one, which for a seeded output differs by design, so it leaves the output asserted
rather than marking anything.

**Current:** step 2 is `readdress` in the `shikumi-outputs` crate, in `crates/outputs/`, the one
owner of re-addressing. It works over either transport: one path-info query and one validity query
for a whole batch, then one add carrying only the NARs whose address isn't valid, each streamed from
the daemon back into it. It reports the NAR bytes it sent per output, so a cutoff is measured rather
than assumed.

The conformance checks build a unit, re-address it, rebuild it with a changed derivation and the
same bytes. They check that the second re-add sent nothing and the dependent's `.drv` and output
were already there; a changed output has to give a new dependent. The derivation executor
re-addresses every unit it builds; the owned sandbox keeps its outputs in Shikumi's cache at their
content-addressed path, and they reach the store only when something asks for them.

### No self-references

A content-addressed source path can't reference itself, so a re-addressed unit output must contain
no reference to its own store path. `readdress` refuses such an output before adding anything,
naming it. Each backend's determinism check also scans the output for its own path.

Units whose output has to reference itself, such as a shared library with a RUNPATH to itself or a
wrapper script, are leaves that aren't re-addressed. They need no cutoff, because nothing in the
graph depends on their bytes.

### Dataflow, not barriers

A downstream `.drv` can only be written once its inputs are re-addressed, so the scheduler starts
each unit as soon as its own inputs are ready, never waiting for a level of the graph. Each of a
build's other steps follows [the same rule](scheduling.md#no-wait-without-a-reason). The latency
floor of an edit is then the depth of the edited path times one step's overhead: the derivation's
fixed cost, the re-add, and a validity query. That floor is measured as a curve over depth.

## A build's walk

**Current:** a backend hands the engine a plan: its units and which units each reads, and the paths
its units read that none of them makes, such as packages' sources. It makes a unit's action once the
engine gives it the outputs of the unit's inputs. A build then runs in three steps:

1. The walk starts a unit as soon as the action index has named an output for each of its inputs,
   when the lookup that found the last one answers. The units one answer releases have their actions
   and derivations made side by side on the data-parallel pool and are looked up in the index in one
   read, while the groups other answers released go on.
2. For a build that roots its outputs in a worktree, the [no-op
   guards](roots-and-state.md#the-no-op-guards) come next, which read files and nothing of the
   store's: when they hold, every unit is reused and the store is never opened. Otherwise what the
   walk found is checked where it lives, as [below](#checking-what-the-walk-found), and a unit whose
   output and inputs are all there is reused.
3. The rest run as dataflow, each unit a task that starts once its own inputs are done. It looks
   itself up again first, since an input it waited for may have given the bytes it had before, which
   is early cutoff, and takes a build slot only to run, as [scheduling](scheduling.md) says.

### Checking what the walk found

In the owned sandbox an output is checked against its record in [Shikumi's cache](cache.md#trust),
and one whose home is the store by whether it's on disk with its references recorded. The build
holds that one open, which keeps it from a collection. An input the build lacks is downloaded,
beside the units where [memory has room](memory-root.md#downloads), and a unit waits only for the
inputs it reads.

In a build of derivations there's one hold over the plan's inputs, everything the walk found, and
the manifests the worktree's generations name, which is one batched query, and a no-op roots from
that answer without asking again. The inputs it found missing are added before any unit starts, or
built beside the units. Each download is a build of its own, at most half the store's operations at
once, since each holds one for its whole download.

The sources a program may list, such as those a build script's run reads, are in the store under
both. Those it lacks go in one add with the outputs of the units that make them, which run first,
and no compile starts until it lands. So every unit reads them at their store paths, which list as a
derivation's do on every filesystem.

## The source-reads index

Every lookup has a second place to look. A unit whose action exposes more source than its program
reads, as a compile is given its package's whole source, has a source-reads key from its backend:
everything the action names but the source. Each run of it records what it read, in the backend's
words, in the state database's source-reads index under that key, beside its output.

A unit's key is made only once the action index misses it, never on a runtime worker. A unit the
walk didn't look up makes its derivation, its index lookup, its key and its source-reads lookup in
one job on the data-parallel pool, so it hands back to a worker once.

A lookup the action index misses takes the newest record under the key whose reads the backend says
still hold. Its output is held and reused like an index hit, though it stands for an action no
sandbox ran, so what the build runs on it is asserted, as [provenance](provenance.md) says.

The record stands for any action with the same key and the same reads, which is sound while the
program's output depends only on what it read. So a backend records none for a run whose output
depends on more: one that refers to the source it was given, or that read something its backend
can't name in the source. An asserted output never replaces a built one for the same reads, as in
the action index.

Reusing a record refreshes it, so a record goes when it's been neither recorded nor reused for the
expiry, or when a build finds its output gone. A key keeps only its newest few sets of reads.

## Pairs are reused whole

A pair's two units are reused only together, and only when their outputs came from one compile,
since whatever reads the metadata unit's output and whatever links the codegen unit's must see one
crate hash. Two runs of one action needn't give one, so neither index is trusted to pair them. A
record of one unit's reads says nothing of the other's. And from rustc 1.100.0 the crate hash covers
the content hash of every source file the metadata names (`-Z metadata-crate-hash`, on by default,
`rustc_metadata/src/rmeta/encoder.rs`), while a seeded run can keep its session's earlier metadata,
so two runs of one action can give two crate hashes.

The state database records, for each codegen output, the metadata output its compile released: a
pair fused in the owned sandbox, or one whose units both built as derivations from an empty start,
which give the bytes a fused run does. The walk keeps a pair's hits only where both units have one
and the codegen output's recorded partner is the metadata output found beside it; otherwise both run
from this build's actions, fused in the owned sandbox. At a unit's own lookup, once it's a task, the
metadata unit offers what it found and the codegen unit decides for both by the same record. A pair
with no record, one whose units ran apart or came from two runs of its tool, runs as one once.

The check costs one indexed read of the partner row per pair both of whose units were found, in one
read per group the walk takes, and reads no output's bytes, so it grows with the units looked up,
never with their size.
