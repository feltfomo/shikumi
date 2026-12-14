# Rust style

How Rust in this repository is written: the lints the gate holds, manifests, errors, contracts, one
definition per shape, types, unsafe code, removing a tree, concurrency and tests. Read it with
[the writing guide](writing.md#code-comments), which owns comments, and
[contributing](contributing.md#dependencies), which owns adding a crate.

Every rule here is enforced by the gate or followed by every crate in the tree. The gate settles
layout and lints; this page covers what it can't check.

## What the gate holds

[The root AGENTS.md's Gates section](../../AGENTS.md#gates) lists the `format`, `clippy` and `nextest`
checks. rustfmt runs with its defaults; the repository has no rustfmt config file. Clippy runs over
tests and binaries as well as libraries with warnings denied, so a lint set to `warn` fails the gate
as surely as one set to `deny`.

The root `Cargo.toml` sets these lints for the whole workspace:

| Lint | Level | Why it's on |
| --- | --- | --- |
| `unsafe_op_in_unsafe_fn` | deny | an unsafe operation needs its own block, even in an unsafe fn |
| `missing_debug_implementations` | warn | every public type can be printed in a failure |
| `unreachable_pub` | warn | `pub` means reachable from outside the crate |
| `clippy::dbg_macro` | deny | no debugging leftovers |
| `clippy::multiple_unsafe_ops_per_block` | deny | an `unsafe` block wraps one operation |
| `clippy::todo` | deny | no unfinished code paths |
| `clippy::undocumented_unsafe_blocks` | deny | every `unsafe` block says why it's sound |

Every crate opts in with `[lints] workspace = true`, and a new crate does the same; the gate's
`lint-manifests` check fails a crate manifest without it. A finding is fixed, not silenced: nothing
in the tree carries an `#[allow]` or `#[expect]`.

## Workspace and manifests

- One Cargo workspace at the root, with resolver 3, edition 2024 and `rust-version = "1.89"`. A
  crate takes its edition, `rust-version`, licence and repository from `[workspace.package]`.
- Dependencies follow [contributing's rules](contributing.md#dependencies). A crate never names
  its own version of a shared dependency.
- A crate that isn't for publishing says `publish = false` and has a one-line `description`.
- The gate builds with the toolchain nixpkgs pins, not with 1.89, so the declared minimum isn't
  checked. Don't rely on it as tested.

## Errors

- A library's errors are its own types: an enum or a newtype with a hand-written `Display` and an
  empty `impl std::error::Error`. The tree uses neither `anyhow` nor `thiserror`.
- An error carries the context a reader needs to act, such as the path that failed to open or the
  scenario that broke, in its message.
- A binary's `main` returns `ExitCode` and prints `<binary>: <message>` to stderr on failure.
- `expect` is for an invariant the code already guarantees, and its message states that invariant:
  `"a schema always serializes"`, not `"failed"`. `unwrap` appears outside tests only on writes to a
  `String`, which can't fail.
- A panic message in a test names what broke and how to fix it, when there's a fix to name.

## Contracts

Every machine contract is JSON with a published schema, validated through serde, as
[the philosophy](../philosophy.md#contracts-are-data-with-a-schema) says. In Rust that looks like
this:

- The schema is generated from the Rust types with schemars and tracked beside the code. A test
  compares the tracked file with the generated one, so the two can't drift.
- Every struct serde reads a contract into has `#[serde(deny_unknown_fields)]`. An unknown field is
  an error, not something to ignore.
- A field that doesn't apply is `null`, never an empty string or a zero. Newtypes such as `Text` and
  `Identifier` reject the sentinels a loose `String` would let through, with `try_from` in serde.
- A contract's writer writes every field, `null` or empty where it has nothing, and never skips one.
  A field a later minor added carries `#[serde(default)]` so older documents still read. schemars
  drops the `default` of a field `skip_serializing_if` would skip, so the schema would require a
  field the writer leaves out; the bench's contract walk test refuses that. The one exception is a
  field a document read from an older minor has to write back without: it skips serializing only
  when it's empty, names its `default` to schemars itself, and the contract's own tests hold the
  round trip. The bench record's `held` is the only such field.
- A rule that spans fields lives in a `TryFrom<Raw…>` conversion: serde reads the raw shape, and the
  public type can only be built through the check.
- A contract records its version in the document, as a type that rejects any other version. A
  reader that still takes what older minors of its major wrote names the oldest with
  `contract_version!`'s `reads_minors_from`, and rejects every version outside that span.

## One definition per shape

A shape that's checked, rendered, documented or named in a message has one definition in code: a
typed record, an enum or a table of typed entries. The checker, the help text that lists valid
names, the generated schemas and the generated pages all read it. In the registry crate that's
`vocabulary.rs`: the declaration record, the manifest's fields as `ManifestField`, and the field
names in `names`.

- A hand-written table in a generated page, a match on field names as string literals, or a list of
  valid names that repeats a definition held elsewhere is a defect, even when every copy agrees
  today, because nothing fails when they drift.
- Handle a closed set with an exhaustive `match` on its enum, so a new entry fails the build until
  every place that handles it does.
- A drift test on a generated file proves only that the file matches its generator. Back the
  generator with a test that walks the definition and fails when the output lacks an entry, as the
  declarations reference's tests do.
- When you find one restatement, look through the whole crate for the rest before fixing any.

## Types and visibility

- Make invalid values unrepresentable where it's cheap: `NonZeroU32` for a count that can't be zero,
  a validated newtype for a constrained string.
- A binary crate's internal items are `pub(crate)`, since `unreachable_pub` flags a `pub` nothing
  outside can reach.
- Every public type derives or implements `Debug`, which the workspace lints hold. Most private
  types derive it too.

## Unsafe code

`unsafe` is allowed where it's the only way to reach the platform, such as `getrusage` through
`libc`. Each `unsafe` block is as small as the call it wraps, and carries a `// SAFETY:` comment that
says why every requirement of that call holds there. The gate holds both halves: Clippy's
`multiple_unsafe_ops_per_block` refuses a block with more than one unsafe operation, and
`undocumented_unsafe_blocks` one without the comment right above it. Whether the comment's reasons
are true is still held in review.

## Removing a tree

A tree is removed through `shikumi_tree::remove_tree`, never std's or Tokio's `remove_dir_all`.
[shikumi-tree's header](../../crates/tree/src/lib.rs) says what its walk holds that theirs
doesn't, and the gate's `lint-removal` check fails a `remove_dir_all` anywhere else.

## Concurrency

Independent work runs on every core, on `shikumi-parallel`'s data-parallel pool, as `repo-check`
does, sized from `available_parallelism` at run time. Where output is a contract, it stays in input
order whatever order the work finishes in.

A measurement is the exception: it runs alone, so it doesn't measure its neighbours. The Cargo
baseline measures from one thread, because its CPU time comes from `RUSAGE_CHILDREN`, which another
thread reaping a child would disturb.

Async code runs on Tokio, one runtime per process, as [the architecture](../architecture/execution.md#the-core)
says. The store transport's operations are async, and the conformance harness drives them from one
current-thread runtime. Independent CLI invocations and daemon requests run as tasks in a `JoinSet`
with a bounded number in flight, owned by the call that started them. A child process is killed, and
a daemon connection closed, when the future that holds it is dropped; a connection goes back to its
pool only after an operation finished cleanly.

Blocking work in async code goes to the blocking pool through
[shikumi-parallel](../../crates/parallel/src/lib.rs), which names the call that started each job in
the trace's wake lines, and the gate's `lint-blocking` check fails a `spawn_blocking` or a `tokio::fs`
call anywhere else, since Tokio runs those on the same pool without a site. A program is started
through `shikumi_parallel::process`, whose spawn runs on that pool too: Tokio's own spawns on the
calling thread and waits there for the program's exec, so the same check fails `tokio::process`.

A wait made on purpose goes through `shikumi_parallel::sleep` on the runtime or `pause` on a
blocking thread, which tell the build's trace where it was made and how long it took, and
`lint-sleeps` fails a bare std or Tokio sleep in product code.

A thread with a reason not to be on a pool, one that waits on a pipe, a child or a peer, is started
through `shikumi_parallel::thread`: `dedicated` for one its owner joins, `beside` for a scope whose
threads end with it. Each is named, counted for the readers and joined by its owner, and a drop on a
runtime worker hands the join to the blocking pool. `lint-threads` fails std's spawn, scope or
builder, or a Rayon pool of its own, anywhere else.

## Algorithms

When [contributing](contributing.md#dependencies) says to write an algorithm yourself rather than
take a crate, say why in the item's doc comment, as `crates/fixtures/src/rng.rs` does. Measure
before doing anything unusual for speed.

## Tests

- Unit tests live in a `#[cfg(test)] mod tests` at the bottom of the file they test.
- A test's name says the behavior it holds, as a phrase: `parallel_map_keeps_input_order`,
  `a_count_other_than_the_model_predicts_is_rejected`.
- Tests that need a directory use `tempfile`, never a fixed path, so tests can run side by side.
- A test pins a reference value when the value is a contract, such as the generator's output for a
  known seed, and says in a comment what changing it changes.
- `unwrap` is fine in a test; a panic there is the failure report.

## Layout

- Imports come in groups separated by a blank line: `std`, then external crates, then the crate's
  own. rustfmt sorts within a group.
