# Rust style

How Rust in this repository is written: the lints the gate holds, manifests, errors, contracts, one
definition per shape, types, unsafe code, removing a tree, concurrency and tests. Read it with
[the writing guide](writing.md#code-comments), which owns comments, and
[contributing](contributing.md#dependencies), which owns adding a crate.

Every rule here is enforced by the gate or followed by every crate in the tree. The gate settles
layout and lints; this page covers what it can't check.

## What the gate holds

[The root AGENTS.md's list of checks](../../AGENTS.md#the-checks) lists the `format`, `clippy` and
`nextest` checks. rustfmt runs with its defaults; the repository has no rustfmt config file. Clippy
runs over tests and binaries as well as libraries with warnings denied, so a lint set to `warn`
fails the gate as surely as one set to `deny`.

The root `Cargo.toml`'s `[workspace.lints]` sets the lints every crate takes, each with a comment
saying why it's on. That table is the one list of them; this page doesn't repeat it.

Every crate opts in with `[lints] workspace = true`, and a new crate does the same; the gate's
`lint-manifests` check fails a crate manifest without it. A finding is fixed, not silenced: nothing
in the tree carries an `#[allow]` or `#[expect]`.

## Workspace and manifests

- One Cargo workspace at the root. A crate takes its edition, `rust-version`, licence and repository
  from the root `Cargo.toml`'s `[workspace.package]`.
- Dependencies follow [contributing's rules](contributing.md#dependencies). A crate never names
  its own version of a shared dependency.
- A crate that isn't for publishing says `publish = false` and has a one-line `description`.
- The gate builds with the toolchain nixpkgs pins, not with the declared `rust-version`, so that
  minimum isn't checked. Don't rely on it as tested.

## Errors

- A library's errors are its own types: an enum or a newtype with a hand-written `Display` and an
  empty `impl std::error::Error`, which the gate's `lint-errors` check holds.
- An error's message includes its cause, and its `source()` returns none. Every binary prints an
  error by its message alone, so a cause in both would print twice under a reporter that walks the
  chain, and nothing here walks it.
- An error carries the context a reader needs to act, such as the path that failed to open or the
  scenario that broke, in its message.
- The tree uses neither `anyhow` nor `thiserror`. `thiserror`'s `#[from]` and `transparent` set
  `source()`, which this convention leaves empty, and a message that lists paths or warnings needs a
  hand-written `Display` anyway. What it would replace is an empty `impl Error` and a `From` impl
  per wrapped error.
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
`libc`. Each `unsafe` block is as small as the call it wraps, and carries a `// SAFETY:` comment
that says why every requirement of that call holds there. The gate holds both halves: Clippy's
`multiple_unsafe_ops_per_block` refuses a block with more than one unsafe operation, and
`undocumented_unsafe_blocks` one without the comment right above it. Whether the comment's reasons
are true is still held in review.

## Removing a tree

A tree is removed through `shikumi_tree::remove_tree`, never std's or Tokio's `remove_dir_all`.
`remove_tree`'s doc in [shikumi-tree](../../crates/tree/src/lib.rs) says what its walk holds that
theirs doesn't, and the gate's `lint-removal` check fails a `remove_dir_all` anywhere else.

## Concurrency

[The shikumi-parallel reference](../reference/parallel.md) says which call to reach for. These are
the rules behind it.

- Independent work runs on every core. A CPU-bound batch, such as hashing, parsing or scanning many
  items, runs on the data-parallel pool, Rayon's global one, sized from `available_parallelism` at
  run time. Async code hands it over with `shikumi_parallel::run`, so it never runs on a runtime
  worker.
- Where output is a contract, it stays in input order whatever order the work finishes in.
- One Tokio runtime per process. A build's is `shikumi_parallel::runtime`: one worker per core the
  build may use, its blocking threads started ahead and kept, and the LIFO slot off.
  [The architecture](../architecture/execution.md#the-core) says why. A harness that drives one
  operation at a time, such as the conformance harness, uses one current-thread runtime.
- A blocking call in async code goes to the blocking pool through `shikumi_parallel::blocking`, and
  a program starts through `shikumi_parallel::process`. The gate's `lint-blocking` check fails a
  `spawn_blocking`, a `tokio::fs` call or a `tokio::process` spawn anywhere else, since Tokio would
  run those without naming where they started, and its spawn waits on the worker for the program's
  exec.
- No std or parking_lot guard, and no `RefCell` borrow, is held across an `.await`. Clippy's
  `await_holding_lock` and `await_holding_refcell_ref` hold it. A Tokio mutex is held across one
  only when the guarded work is itself async, such as reading the jobserver's pipe.
- Concurrent work has an owner. Independent CLI invocations and daemon requests run as tasks in a
  `JoinSet` with a bounded number in flight, owned by the call that started them.
- A child process is killed, and a daemon connection closed, when the future that holds it is
  dropped. A connection goes back to its pool only after an operation finished cleanly.
- A wait made on purpose goes through `shikumi_parallel::sleep` or `pause`, which tell the build's
  trace where and how long. `lint-sleeps` fails a bare std or Tokio sleep in product code.
- A thread with a reason not to be on a pool, one that waits on a pipe, a child or a peer, starts
  through `shikumi_parallel::thread`, named, counted and joined by its owner. `lint-threads` fails
  std's spawn, scope or builder, or a Rayon pool of its own, anywhere else.
- No allocation or clone inside a loop without a reason. Reuse a buffer or a collection across
  iterations, and take a reference where the loop doesn't need to own the value. Review holds this.

A measurement is the exception to every core: it runs alone, so it doesn't measure its neighbours.
The Cargo baseline measures from one thread, because its CPU time comes from `RUSAGE_CHILDREN`,
which another thread reaping a child would disturb.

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
