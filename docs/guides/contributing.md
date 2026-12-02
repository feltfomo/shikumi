# Contributing

Everyone who changes this repository reads this page, people and agents both. It covers the dev
shell, the gate, the benchmark harness, tests, dependencies and scratch. [The philosophy](../philosophy.md)
has the reasons behind these rules, and [working as an agent](agents.md) adds the rules that apply only to
agents.

The tree holds three things. The repository's own tooling: a dev shell, the gate, the benchmark
harness in `bench/`, the gate's checks in `tools/repo-check/`, and the reader of Nix's internal-json
log in `tools/nixlog/` that the gate and the harness share. The first crates of the core in
`crates/`: derivation synthesis, the store transport over the worker protocol and the CLI,
re-addressing, root generations and the warm manifest for built outputs, the per-user state database
with its provenance records, the push path, the data-parallel pool their CPU-bound batches share,
the stat cache the registry and the Rust backend hash files through, the engine with its executors,
the Rust backend and the builder program its units run, and the conformance harness that checks them
against every supported Nix. And the declaration layer: `shikumi.lib` in `nix/declarations/` with
its nix-unit tests; the registry document's crate in `crates/registry/`, which holds the checker,
the producer and the context cache it evaluates through; the lock's crate in `crates/lock/`; and the
`shikumi` command in `crates/cli/`, whose subcommands are the registry viewer, the lock's writer and
the build. The rest of Shikumi is designed and not built; [the capability
page](../capabilities/README.md) gives each part's status.

## The shell

The flake's default dev shell has every tool the loop needs: Cargo and rustc, rustfmt, Clippy,
cargo-nextest, nixfmt, statix and deadnix, and on Linux perf, for profiling a build. Enter it from
the repository root.

```fish
nix develop
```

This flake is the repository's own tooling. Shikumi the product doesn't evaluate through flakes, and
nothing here is a pattern for how a consuming repository will use it.

## The gate

The gate runs every flake check from the repository root, with build slots and cores sized from the
machine rather than from the host's Nix settings, and the checks that declare memory admitted by
what the machine has.

```fish
nix run .#gate
```

[The root AGENTS.md's Gates section](../../AGENTS.md#gates) owns the gate: its checks, what each runs,
the quick forms to run while you work, and what a new file needs before the checks can see it. Run
those quick forms inside the shell.

A format finding is fixed by the formatter, not by hand: `cargo fmt --all` for Rust, and `nixfmt`
on the Nix file it names.

## The benchmark harness

`shikumi-bench`, in `bench/`, generates the benchmark fixtures, runs the plain-Cargo baseline and
validates result records. [The benchmark harness reference](../bench/README.md) says
what each fixture and the baseline measure.

```fish
cargo run -q -p shikumi-bench -- generate rust-workspace --seed 1 --out .runtime/bench/ws
cargo run -q -p shikumi-bench -- generate overhead --shape chain --units 100 --out .runtime/bench/chain.json
cargo run -q -p shikumi-bench -- cargo-baseline --seed 1 --work-dir .runtime/bench/work --out .runtime/bench/records.jsonl \
  --commit (git rev-parse HEAD) --repetition 0
cargo run -q -p shikumi-bench -- validate .runtime/bench/records.jsonl
```

Generating prints the fixture's digest. The baseline appends one JSON line per build to its `--out`
file. Every command that measures names the commit it measures with and which run of its campaign
it is, `--commit` and `--repetition`, and each record it writes holds both. `--help` on any subcommand lists its options.

`shikumi-bench store populate`, `store gc` and `store delete` measure the store's own operations:
they fill a store and free space in it, so they refuse to run unless `/etc/shikumi/disposable-store`
declares the store disposable. Only the flake's Linux-only `measure-gc-*` packages have one. Each
is a NixOS test driver whose VM runs `plan.sh` from the directory the driver's `XDG_RUNTIME_DIR`
names, under `shared-xchg/`, as an untrusted user, and copies that user's `out/` back beside it.
Inside, a collection is measured like this:

```bash
shikumi-bench store gc --work-dir "$HOME/small" --units 2000 --builds 4 --keep 2 \
  --iterations 2 --out "$HOME/out/small.jsonl" --machine measure-control \
  --commit "$COMMIT" --repetition 0
```

`COMMIT` there is the measured commit's full hash, which `plan.sh` sets.

When you change a type in one of the harness's contracts or in the build trace, regenerate its
tracked schema in the same change; a test fails until you do.
[The Rust style guide](rust-style.md#contracts) says how contract types are written.

```fish
cargo run -q -p shikumi-bench -- schema --write .
```

## Tests

- Rust behavior is tested with the workspace's own tests under cargo-nextest.
- Nix evaluation and module behavior are tested in pure Nix with nix-unit and flake checks, never
  through a Python or shell driver.
- A test checks behavior the code promises: the regression, the boundary, the state change, the
  failure path. A test that asserts a constructor set the field you passed it proves nothing.
- A test that passes only when run alone is a defect to fix, not a reason to serialize the suite.

## Dependencies

A maintained crate is tested code; a hand-rolled one is untested code. Before adding one, check
whether it's already in the tree, that it's maintained and widely used, that its licence works with
MPL-2.0, and that it doesn't pull in a second async runtime or a second major version of a crate
already here. Declare it once in the root `Cargo.toml`'s `[workspace.dependencies]` and take it in a
crate with `.workspace = true`.

Write it yourself when it's a few lines, when it owns a core invariant, or when the crate brings a
framework to solve a small problem. `bench/src/rng.rs` is the example: the fixture's bytes are a
contract, and `rand` doesn't promise value stability between versions.

The Nix side takes no input beyond nixpkgs and nix-unit.

## Commits

The root [AGENTS.md owns the commit rules](../../AGENTS.md#commits). Stage files by name.

## Scratch

Scratch lives where [the root AGENTS.md](../../AGENTS.md#where-things-live) puts it. The work that
creates scratch removes it, apart from evidence someone asked to keep, and a probe worth keeping
becomes a maintained test or tool before the work is done.
