# Working in Shikumi

The global standing instructions apply. This file adds the rules specific to this repository; where they
disagree, this file wins.

## Where things live

- Plans, roadmaps and research live outside this repository. Nothing here depends on them.
- `docs/` is product documentation: what Shikumi does and how to use it. Its front door is
  [docs/README.md](docs/README.md). [The philosophy](docs/philosophy.md) holds the laws behind these
  rules. Read [contributing](docs/guides/contributing.md) before any change,
  [writing](docs/guides/writing.md) before any doc or comment, and
  [working as an agent](docs/guides/agents.md) if you're one. The Nix and Rust style guides are in
  [docs/guides/](docs/guides/).
- `.runtime/` is gitignored. Scratch work and anything you keep as evidence of a run go there, never in
  a tracked path.

## Worktrees

The repository is worked with jj. Each agent that writes has its own jj workspace, outside the
checkout and never inside it, made from the main checkout with `jj workspace add`. There are no Git
worktrees, branches or merge commits: changes land on `main` in a straight line. jj's own commands
are where to look, and Git is for reading.

## Protected invariants

These hold for every change. Relaxing one is a design decision, not something a change does on its own.

- Shikumi runs on CppNix, Determinate Nix and Lix. It uses only what all three share: input-addressed
  and fixed-output derivations, content-addressed store paths and the daemon worker protocol. No
  content-addressed derivations, dynamic derivations, recursive Nix or import-from-derivation.
- The Nix side depends on nixpkgs and nix-unit and nothing else. The Rust side may use crates under the
  dependency rules in the standing instructions.
- The host's Nix is never changed. Other implementations are tested in VMs or separate stores.
- Every machine contract is JSON with a published schema, validated in Rust through serde.
- Each concern has one owning component. A superseded path is removed in the change that replaces it.
- No repository-specific vocabulary in Shikumi. A consuming repository fills Shikumi's extension slots
  from its own declarations.
- This repository is public. It never names, describes or vendors code from a private consumer.
- A claimed speedup is measured on the benchmark fixtures, not asserted.

## Commits

Subject `area: message`, lowercase, imperative. A body is a blank line then `- ` bullets, one imperative
sentence per change. No attribution trailers. What a jj change holds is what lands.

## Gates

The gate is `nix run .#gate` from the repository root. It evaluates every output with `nix flake
check --no-build`, then builds the checks with `nix build -L --keep-going --log-format
internal-json`, naming each check's derivation as one evaluation listed it so no build evaluates
the flake again, each with `--max-jobs` and `--cores` set to the cores the machine gives the
process, read by Rust's `available_parallelism`, which follows CPU affinity and cgroup limits,
rather than whatever the host's Nix sets for every other build. A check that declares `memory`, in
MiB on its attribute set, as each conformance check does from its VMs' table, builds alone in a
Nix of its own, started while the declared checks running fit the memory available as the gate
started and the memory available now covers it. Both figures are read from `/proc/meminfo`, bounded
by the gate's cgroup. Every other check, and every derivation a declared check needs before its
own, builds in one Nix from the start. A check that waits says
what it waits on; one above all the gate may use is refused by name, and the gate fails. It times
each build from the logs, and when the builds end it prints its wall against the last green gate's,
kept in `.runtime/gate/last-green`, and names every part that grew by more than 10% and more than a
second. A caller that passes `--log-format` gets Nix's lines exactly as Nix wrote them. Arguments
after `--` go to every Nix the gate runs, such as `nix run .#gate -- --log-format internal-json`.
`tools/gate` says why each size is what it is. It builds every check in the flake's `checks` output
for the current system:

- `format`: `cargo fmt --check` over the workspace and `nixfmt --check` over every `.nix` file.
- `nix-lint`: statix and deadnix over every `.nix` file.
- `clippy`: Clippy on every workspace target, warnings denied.
- `nextest`: the workspace's tests under cargo-nextest, including a real Cargo baseline run over a tiny
  generated workspace. Every test has a deadline, set in `.config/nextest.toml`: one still running
  past it is ended and fails by name. The run goes through `repo-check writes`, which gives the
  tests every XDG directory in a scratch home of its own, leaves HOME as it is, and fails the check
  naming each path a test created, changed or removed in the source tree or `/dev/shm`. Under each
  toolchain the flake supports beyond its first, it runs `rdeps(shikumi-rust)` again. Before the tests, it strips
  the `[target]` tables nixpkgs' cargo setup hook writes into the build's Cargo config.
- `links`: every relative link in a tracked Markdown file reaches a tracked path, and a fragment into a
  Markdown file names one of its headings or HTML anchors.
- `private-names`: no tracked file or path contains a protected name. The names are held only as salted
  digests in `tools/repo-check`; add one with `repo-check digest`, which reads it from stdin.
- `lint-attributes`: no tracked Rust file carries an `allow` or `expect` attribute, on its own or inside
  `cfg_attr`, since a finding is fixed rather than silenced.
- `lint-test-modules`: a `#[cfg(test)]` module in a crate's `src/` that holds tests is named `tests`,
  as the Rust style guide has unit tests live; a file module is followed to its tracked file. A
  test-only module holding none, such as a shared fixture or a probe, passes.
- `lint-pipes`: no pipe in a tracked Nix file, or in a shell script that turns on pipefail, ends in a
  reader that stops before its input does, such as `grep -q` or `head`: under pipefail the command
  writing into it can die of SIGPIPE and fail the pipeline by timing.
- `lint-errexit`: no shell function is called where bash ignores `set -e`, in a shell script that
  turns it on, a Nix file's indented strings, or a script either sources: after `if`, `elif`,
  `while`, `until` or `!`, or before a `&&` or `||`, where a failing command inside it doesn't stop
  it. A step that has to be tested runs as a background job, and only its `wait` is tested. Every
  shell script that turns `set -e` on, and every indented string in a Nix file that runs its own
  `set -e`, also runs `shopt -s inherit_errexit`, since bash drops `set -e` inside every command
  substitution without it.
- `lint-removal`: no tracked Rust file outside `crates/tree` names `remove_dir_all`, std's or
  Tokio's, so every tree is removed through shikumi-tree's descriptor walk.
- `lint-spawns`: no product Rust code outside `crates/descriptors` makes a command with std's or
  Tokio's `Command::new`, so every program a Shikumi process starts gets back the descriptor limit
  the process was started with. The harnesses, the Rust builder and tests are passed over, each
  for the reason `tools/repo-check` gives.
- `lint-blocking`: no tracked Rust file outside `crates/parallel/src/` names Tokio's
  `spawn_blocking`, `tokio::fs` or `tokio::process`, so every job the blocking pool runs is started
  through shikumi-parallel, which records the call that started it for the trace's wake lines, and
  no program is spawned on a runtime worker, which would wait there for the program's exec.
- `lint-sleeps`: no product Rust file outside `crates/parallel/src/` names std's `thread::sleep`
  or Tokio's `time::sleep`, so every wait Shikumi makes on purpose goes through
  `shikumi_parallel::sleep` or `pause`, which tell the build's trace where and how long. The
  harnesses and tests are passed over, each for the reason `tools/repo-check` gives.
- `lint-threads`: no Rust file outside `crates/parallel/src/` names std's `thread::spawn`,
  `thread::scope` or `thread::Builder`, or Rayon's `ThreadPoolBuilder`, so every thread a Shikumi
  process starts outside its pools goes through `shikumi_parallel::thread`, which names it, counts
  it and leaves it to its owner to join. Tests are passed over.
- `lint-machine`: no product Rust file outside `crates/stat/src/host.rs` and the `shikumi` binary's
  `main` names `Machine::here`, `Boot::host` or `Procfs::here`, so the machine's boot and procfs are
  read once, where a binary starts, and every reader takes them from there, as a test gives its
  own. The harnesses and tests are passed over, each for the reason `tools/repo-check` gives.
- `lint-manifests`: every crate manifest carries `[lints] workspace = true`, since one without it
  drops the workspace's Clippy denials silently.
- `conformance-cppnix-2-35`, `conformance-determinate-3-24`, `conformance-lix-2-95` and
  `conformance-lix-2-96`: one NixOS test per Nix implementation, defined in `nix/conformance.nix`,
  with a VM for each transport, which run at once, each with a store of its own. In each VM an
  untrusted user runs `shikumi-conformance` once, through the CLI, the daemon socket or `ssh-ng`,
  comparing every store path Shikumi computes, and what early cutoff and roots do with them, with
  what that VM's daemon registers and reports. The runs also build the same actions
  through both of the engine's executors and compare their outputs, and check confirmation, the
  sandbox's fallback, Ctrl-C, and that a build's trace names exactly the store paths it added, so
  deleting them leaves the store as it was. Over the socket they hold a collection in the window
  between a build's return and its owner's hold, which takes nothing the build reused from the
  store, and check that a build whose owner can't start does the owner's work before it returns,
  each beside a run with an owner planted to exit before its hold, whose reading has to differ.
  Each run ends by collecting garbage in its VM's store.
  These checks exist only on Linux, and they need KVM: without `/dev/kvm` and the `kvm` system
  feature the builder refuses them. Each boots three VMs and builds its Nix if the cache lacks it;
  Determinate Nix is built from source.
- `declarations`: the declaration layer's nix-unit tests, in `nix/declarations/tests/`: the factory,
  serialization and its source positions, the vocabulary, `compose` on the fixture repositories
  beside them, the catalog's reading of the pinned nixpkgs, its overlay and its packages'
  propagation, the layer's copy of the names it shares with the registry crate, and the module
  adapter in NixOS, in Home Manager from nixpkgs' pin of its source, and against a copy of
  flake-parts' option declarations.
- `registry-no-builds-cppnix-2-35`, `registry-no-builds-determinate-3-24`, `registry-no-builds-lix-2-95`
  and `registry-no-builds-lix-2-96`: under that implementation, each fixture made a Git repository
  with a lock by `nix/declarations/tests/repository.sh`, the packaged `shikumi` serializes the
  basic and broken fixtures' declarations, catalogs included, exactly as `crates/registry/fixtures/`
  holds them, and refuses each planted declaration or catalog under `nix/declarations/tests/planted/`,
  which reaches for a build's output, a program, or a read outside the keyed files, with a finding
  whose own line names what it planted; a control evaluation without the producer's refusals has
  to reach it, through a copy of the layer that withholds no builtin. The planted toolchain context
  resolves its package to the path a control build writes, and builds nothing, and each planted
  case that reads where the evaluator reads its copy prints the same under two cache directories,
  or is refused the same way under both. The failures fixture's evaluation failures classify as the
  tracked reference has them, every project evaluated beside the others on one core matches it
  focused on alone, and a fault planted in a copy of the layer comes back as a Shikumi bug. The
  basic fixture also comes out as its reference has it with a collection trying to start between
  a run's roots and its copies landing, with keyed copies placed rather than copied by an
  evaluator, and with an unregistered tree planted at each keyed copy's path. These steps run side
  by side, apart from those three, which each need a cache of their own and take turns. The findings
  as that
  implementation renders them are kept in the result, and fail the check if they name Shikumi's own
  files or a store path. The document and the rendered findings those declarations give are held by
  the registry crate's tests. Defined, with the next two, in `nix/declarations-checks.nix`, and run
  by `nix/declarations-no-builds.sh`.
- `registry-cli`: the packaged `shikumi`, on one implementation, accepts the basic fixture with its
  tracked document and refuses the broken and failures fixtures with their tracked findings, each on the
  stream and with the exit code each view uses, a manifest that doesn't parse with one finding, and a
  repository with no lock or a broken one before evaluating anything. On Linux it first holds the
  space budgets' mechanism: a write past a budget of its own fails with ENOSPC, naming the budget.
- `registry-worktrees`: the document from two Git worktrees of one commit at different paths, with
  different untracked files, is byte-identical, and neither worktree's files change. A planted
  declaration that writes its directory's name and a listing of the repository into the document
  gives both the same findings, the name refused as the location, while a control evaluating each
  checkout itself tells them apart.
- `lock-merge`: two branches that each pin a different toolchain source with `shikumi lock pin`
  merge without a conflict, and the same pin moved on both branches conflicts in its one shard.
- `declarations-reference`: `docs/capabilities/declarations-reference.md` is exactly what `shikumi registry
  reference` generates from the vocabulary.
- `docs-history`: no page under `docs/` outside `docs/records/` carries a history marker: a phase or
  band number, a date, an effort, or changelog phrasing such as "as of" or "no longer".
- `docs-length`: no page under `docs/` outside `docs/records/` runs past 400 lines, and none of
  its paragraphs or list items past 5 sentences, unless it carries the marker
  [the writing guide](docs/guides/writing.md#keep-it-light) gives for going over, with its reason.
- `rust-toolchain`: the flake's `rust-toolchain` package builds, the Rust builder in it compiled by
  rustc from its own files and the crates its `Cargo.toml` names, as the benchmark harness builds it.
- `rust-builder-lock`: nix-unit cases in `nix/rust-builder/tests.nix` that edit the parsed
  `Cargo.lock` and check the Rust builder's derivation moves when libc's entry moves and stays when
  any other entry does.
- `dependency-source`: nix-unit cases in `nix/stubbed-tests/tests.nix` that check the workspace
  `nix/stubbed.nix` stubs and the dependency builds `nix/dependency-builds.nix` makes from it. Its
  source is the manifests, the lock and the Cargo config alone, an edit to a member's source leaves
  it as it was, and
  an edit to the lock moves it. Each dependency build stays as it was across an edit to a member's
  source, nextest's with repo-check among its check's tools and the toolchain in its environment.

`clippy`, `nextest` and the binaries the other checks run each start from a dependency build of
their own: the same command over the workspace with every member stubbed, built once for each
`Cargo.lock` and reused by every tree after, so a tree's edit compiles only the workspace's own
crates. The gate's entry is built from the same stubbed workspace, with its own two crates,
shikumi-parallel and every workspace crate they depend on whole.
A dependency build runs with only the tools its own command needs, never the check's environment or
a tool built from the workspace, or every edit would move it.

A green gate leaves its dependency builds in the store on purpose, so the next gate under the same
`Cargo.lock` starts from them. This is the one exception to the standing rule that a run's store
paths are freed when it ends. The gate roots each output under the main checkout's
`.runtime/gate/kept/<lock>/`, and `.runtime/gate/kept/record` names every kept path with its size,
its lock's Git blob hash and the branch that kept it. The gate prints the record's total each time,
and keeps nothing that would take it past 2 GB. Once no local branch has a lock, the gate lets that
lock's set go and prints each path; `nix run .#gate released` lists what's been let go, and the run
that let it go frees it with the store-delete tool, in the same call as its own paths. `nix run
.#gate release` lets every kept set go and lists every path, so freeing them all is
`nix run .#gate release | <store-delete> -`, where `<store-delete>` is the tool the standing
instructions name. Each run, red or green, writes the gate's own entry and its derivation, every
derivation Nix built for it, each output they name, and every derivation under the checks that needs one of them but wasn't built, such as a
check a failed build stopped, to `.runtime/gate/added` in the checkout it ran in, which a run that
frees its own store paths gives the standing instructions' recorder as its list of what it added.

The checks, and the gate's entry, see only what Git tracks, so a new file is seen once a jj
command, such as `jj status`, has run since. For quick passes while working, run the same tools
inside `nix develop`: `cargo nextest run`, `cargo clippy --all-targets`, and
`git ls-files -z | cargo run -q -p repo-check -- links` (or `names`, `history`, `length`, `attributes`, `pipes`,
`errexit`, `removal`, `spawns`, `blocking`, `sleeps`, `threads`, `machine`, `manifests` or `test-modules`), and `cargo run -q -p repo-check --
writes --scratch .runtime/scratch-home --watch . --watch /dev/shm --skip ./target --skip ./.runtime --
cargo nextest run`
for the test run's writes. Outside the gate's sandbox, `/dev/shm` is the machine's, so that form
also names what other programs wrote there while the tests ran.
One conformance check builds on its own with `nix build --no-link --print-out-paths
.#checks.x86_64-linux.conformance-lix-2-95`; its reports are `report-cli.txt`, `report-socket.txt` and
`report-ssh.txt` at the path it prints, each beside the
run's stderr, and the build log prints them too. A run's stderr has a line as each of its steps
starts and as each store operation starts and ends or is dropped, numbered so they pair up, and an
operation left unanswered for ten minutes fails the run, naming its step and operation: a run that
hangs says where.

The declaration checks build alone the same way, such as `nix build --no-link --print-out-paths
.#checks.x86_64-linux.declarations`. The `registry-no-builds-*`, `registry-cli` and `registry-worktrees`
checks keep each run's output and stderr at the path the build prints. On Linux each runs on a tmpfs of its own, sized by the budget beside it in
`nix/declarations-checks.nix`, so it needs a build sandbox that lets a build make a user namespace;
one that outgrows its budget fails with ENOSPC and names the budget.

A full gate run is a long run. It goes through the maintainer's run queue, as the standing instructions
say.
