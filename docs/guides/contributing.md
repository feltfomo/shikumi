# Contributing

Everyone who changes this repository reads this page. It covers the dev shell the flake offers, the
gate, the benchmark harness, tests, dependencies and what Git ignores. [The
philosophy](../philosophy.md) has the reasons behind these rules.

The tree holds three things. The repository's own tooling: a dev shell, the gate, the benchmark
harness in `bench/`, and the gate's checks in `tools/repo-check/`. The first crates of the core in
`crates/`: the reader of Nix's internal-json log that the gate, the harness and the CLI transport
share, derivation synthesis, the store transport over the worker protocol and the CLI,
re-addressing and root generations for built outputs, the per-user state database with its
provenance records, Shikumi's own cache of outputs, the push path, the
data-parallel pool their CPU-bound batches share, the stat cache the registry and the Rust backend
hash files through, the engine with its executors, the Rust backend and the builder program its
units run, and the conformance harness that checks them against every supported Nix. And the
declaration layer: `shikumi.lib` in `nix/declarations/` with its nix-unit tests; the registry
document's crate in `crates/registry/`, which holds the checker, the producer and the context cache
it evaluates through; the lock's crate in `crates/lock/`; and the `shikumi` command in
`crates/cli/`, whose subcommands are the registry viewer, the lock's writer and the build. The rest
of Shikumi is designed and not built; [the capability page](../capabilities/README.md) gives each
part's status.

## The shell

The flake has a dev shell with every tool the loop needs, the ones `devShells.default` in
`flake.nix` lists, for anyone with Nix:

```
nix develop
```

This flake is the repository's own tooling. Shikumi the product doesn't evaluate through flakes, and
nothing here is a pattern for how a consuming repository will use it.

## The gate

The gate runs every flake check from the repository root. [The root
AGENTS.md](../../AGENTS.md#gates) says how to run it, and [its list of
checks](../../AGENTS.md#the-checks) names each one. This section says what the gate does with them.

```
nix run .#gate
```

It evaluates every output with `nix flake check --no-build`, then builds the checks with
`nix build -L --keep-going --log-format internal-json`. Each check's derivation is named as that one
evaluation listed it, so no build evaluates the flake again.

- **Cores.** Each Nix it runs gets `--max-jobs` and `--cores` set to the cores the process may use,
  read by `available_parallelism`, which follows CPU affinity and cgroup limits. The host's Nix
  settings don't decide them.
- **Memory.** A check that declares `memory`, in MiB on its attribute set, builds alone in a Nix of
  its own. It starts once the declared checks already running fit the memory available when the
  gate started, and the memory available now covers it. Both figures come from `/proc/meminfo`,
  bounded by the gate's cgroup. Every other check builds in one Nix from the start, with every
  derivation a declared check needs first.
- **Waits and refusals.** A check that waits says what it waits on. One that needs more memory than
  the gate may use is refused by name, and the gate fails.
- **Times.** It times each build from the logs. When the builds end it prints its wall time against
  the last green gate's, kept in `.runtime/gate/last-green`, and names every part that grew by more
  than 10% and more than a second.
- **Logs.** A caller that passes `--log-format` gets Nix's lines exactly as Nix wrote them.
  Arguments after `--` go to every Nix the gate runs, such as
  `nix run .#gate -- --log-format internal-json`.

`tools/gate` says why each size is what it is.

### What it keeps

`clippy`, `nextest` and the binaries the other checks run each start from a dependency build of
their own. A dependency build is the same command over the workspace with every member stubbed,
built once for each `Cargo.lock` and reused by every tree after, so a tree's edit compiles only the
workspace's own crates. The gate's entry is built from the same stubbed workspace, with its own two
crates, shikumi-parallel and every workspace crate they depend on whole.

A dependency build runs with only the tools its own command needs. It never takes the check's
environment or a tool built from the workspace, or every edit would move it.

A green gate leaves its dependency builds in the store on purpose, so the next gate under the same
`Cargo.lock` starts from them. This is the one exception to the rule that a run frees the store
paths it added.

- The gate roots each output under the main checkout's `.runtime/gate/kept/<lock>/`.
- `.runtime/gate/kept/record` names every kept path with its size, its lock's Git blob hash and the
  branch that kept it. The gate prints the record's total each time, and keeps nothing that would
  take it past 2 GB.
- Once no local branch has a lock, the gate lets that lock's set go and prints each path.
  `nix run .#gate released` lists what's been let go, one path a line, for whatever tool frees a
  list of store paths, in the same call as the run's own paths.
- `nix run .#gate release` lets every kept set go and lists every path. Freeing them all is
  `nix run .#gate release | <store-delete> -`, where `<store-delete>` is whatever tool frees a
  list of store paths, one a line, from stdin.

### What it records

Each run, red or green, lists the store paths it made in a file of its own in the checkout it ran
in, `.runtime/gate/runs/<run>`, and its last lines name that file. The list holds the gate's entry
and its derivation, every derivation Nix built for the run, each output they name, and every
derivation under the checks that needs one of them but wasn't built, such as a check a failed build
stopped. No run overwrites an earlier run's list, and the gate keeps the newest 16, removing older
ones as it writes a new one.

### Running parts of it

A format finding is fixed by the formatter, not by hand: `cargo fmt --all` for Rust, and `nixfmt`
on the Nix file it names.

The `nextest` check's watch over the tests' writes runs on its own inside the shell:

```
cargo run -q -p repo-check -- writes --scratch .runtime/scratch-home --watch . --watch /dev/shm \
  --skip ./target --skip ./.runtime -- cargo nextest run
```

Outside the gate's sandbox, `/dev/shm` is the machine's, so that form also names what other
programs wrote there while the tests ran.

A conformance check built alone, such as `conformance-lix-2-95`, keeps `report-cli.json`,
`report-socket.json` and `report-ssh.json` at the path it prints, each beside the run's stderr.
The build log prints them too. A run's stderr has a numbered line as each of its steps starts, and
as each store operation starts and ends or is dropped. An operation left unanswered for ten minutes
fails the run, naming its step and operation, so a run that hangs says where.

The `registry-no-builds-*`, `registry-cli` and `registry-worktrees` checks keep each run's output
and stderr at the path the build prints. Each runs on a tmpfs of its own, sized by the
budget beside it in `nix/declarations-checks.nix`. So each needs a build sandbox that lets a build
make a user namespace. One that outgrows its budget fails with ENOSPC and names the budget.

## The benchmark harness

`shikumi-bench`, in `bench/`, generates the benchmark fixtures, runs the plain-Cargo baseline and
validates result records. [The benchmark harness reference](../bench/README.md) says
what each fixture and the baseline measure.

```
cargo run -q -p shikumi-bench -- generate rust-workspace --seed 1 --out .runtime/bench/ws
cargo run -q -p shikumi-bench -- generate overhead --shape chain --units 100 --out .runtime/bench/chain.json
work=$(mktemp -d)
cargo run -q -p shikumi-bench -- cargo-baseline --seed 1 --work-dir "$work" --out .runtime/bench/records.jsonl \
  --commit "$(git rev-parse HEAD)" --repetition 0
cargo run -q -p shikumi-bench -- validate .runtime/bench/records.jsonl
```

Generating prints the fixture's digest. The baseline appends one JSON line per build to its `--out`
file. It refuses a work directory below a Cargo config that sets rustflags, as this repository's
does, so its work goes outside the repository. Every command that measures names the commit it
measures with and which run of its campaign it is, `--commit` and `--repetition`, and each record
it writes holds both. `--help` on any subcommand lists its options.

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

```
cargo run -q -p shikumi-bench -- schema --write .
```

## The platform matrix

The platform matrix boots each machine of
[nix/platforms/machines.nix](../../nix/platforms/machines.nix) in QEMU and runs Shikumi's checks in
it, as [testing Shikumi](../capabilities/testing.md#the-platform-matrix) says. It needs Linux with
KVM, and it's never part of the gate. One machine runs alone:

```
nix run .#platforms -- run debian-nix-multi
```

`--all` runs every machine, one at a time. Each machine's result goes under `.runtime/platforms/`,
in place of an earlier run's, with `summary.tsv` giving each machine's outcome, wall time and CPU
time. A machine passes when its install and run finish, no check fails, and each planted fault
fails its check.

A fault in a check the machine skipped, such as the socket's where there's no
daemon, doesn't apply and is skipped too; one in a check that failed shows nothing and fails the
machine. The command exits 1 when a machine fails. So does `nix build` of one machine's
`legacyPackages.x86_64-linux.platforms.machines.<machine>`, while its run's result stays at
`platforms.results.<machine>`.

A run frees what it added to the store only through a command you give it, which reads store paths
on stdin, one a line:

```
nix run .#platforms -- run --all --free-with '<command that frees the paths on stdin>'
```

It builds what every machine shares first and frees it last. After each machine it hands that
machine's paths to the command, its evaluation's derivations and sources among them, and fails if
any is still in the store, so a machine leaves only its result behind. A machine that stops, as on
the free-space floor, still lists and frees what it added, then frees what's shared, and the summary
has the machines so far. Without `--free-with` it runs one machine and lists its paths in
`.runtime/platforms/<machine>.added`. Each boot's disk is an overlay of fixed size, so a machine
can't grow past its budget, and a run stops a build that would take free space below `--floor-gib`,
50 by default.

A question that needs only some checks runs a machine with those, and with the faults it needs:

```
nix run .#platforms -- run --check no-op --check sandbox-fallback --fault no-op debian-nix-multi
```

`--check` and `--fault` each replace the whole list, and the run builds the matrix's `override`
with them. `--check` without `--fault` plants faults in the checks chosen alone, and `--no-faults`
plants none. With empty lists, as the override takes them, a machine installs and reads its facts.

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

## What Git ignores

`.runtime/` is ignored by Git, so nothing written there is tracked or seen by the checks. The gate
keeps its records under `.runtime/gate/`.
