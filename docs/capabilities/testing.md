# Testing Shikumi itself

Shikumi's own behavior is tested in the tool that owns it: Nix in pure Nix, Rust under nextest.
Every store path Shikumi computes, and what its transports, cutoff and roots do, is checked against
every supported Nix implementation in a VM of its own, as a user the daemon doesn't trust.

| Capability | Status |
| --- | --- |
| Nix evaluation and module behavior tested in pure Nix with nix-unit and flake checks | Current |
| Rust behavior tested with nextest | Current |
| Store paths, transports and cutoff conformance-tested against all three, on Linux | Current |
| Benchmark fixtures, in [the benchmark harness](../bench/README.md) | Current |

[The root AGENTS.md](../../AGENTS.md#gates) lists every check of the gate. How the transports and the
derivation crate the conformance checks hold work is in [the store transport](../architecture/store-transport.md)
and [derivations and early cutoff](../architecture/cutoff.md).

## Declarations and the registry

The gate's `nextest` check runs every workspace test, the checker's included. Its `declarations`
check runs the declaration layer's nix-unit tests against fixture repositories and in each module
system.

The `registry-no-builds-*` checks, one per Nix implementation, hold the declarations each
implementation serializes from those fixtures to one tracked reference. The checker's tests hold what
those declarations give: the document and the rendered findings. For a fixture whose declarations
fail to evaluate:

- each implementation's failures have to classify as one tracked reference;
- every project evaluated beside the others on one core has to match it evaluated alone;
- a fault planted in a copy of the layer has to come back as a Shikumi bug.

`registry-cli` and `registry-worktrees` run the packaged `shikumi` on them, and
`declarations-reference` holds the generated reference page to the vocabulary.

## Store conformance

Status: current on Linux; unverified on macOS.

Every store path Shikumi computes has to equal, bit for bit, what each Nix implementation computes.
Both store transports, early cutoff and roots have to work against each one as a user the daemon
doesn't trust. The gate checks that against four implementations, each in its own NixOS VM:

| Implementation | Version | Built from | Worker protocol |
| --- | --- | --- | --- |
| CppNix | 2.35.3 | the pinned nixpkgs | 1.37 |
| Determinate Nix | 3.24.2 | its source tag, with nixpkgs' Nix packaging | 1.37 |
| Lix | 2.95.4 | the pinned nixpkgs | 1.35 |
| Lix | 2.96.0 | the pinned nixpkgs | 1.35 |

Each implementation's test boots a VM for each transport, and in each a user the daemon doesn't
trust runs `shikumi-conformance` once. The transports are the Nix CLI, the worker protocol on the
daemon's socket, and `ssh-ng` to its own machine as the same user. The three run at once, since each
has a store of its own: a run reads its whole store and collects it, which would cut across another
run's work in a store they shared.

Each run computes paths with the derivation crate, sends them through its transport and records its
value beside the daemon's for every check.

### The checks

| Check | Holds |
| --- | --- |
| `.drv` paths and the file's exact bytes | for derivations with no inputs, input sources, input derivations two levels deep, several outputs, flat and recursive fixed outputs, a fixed output with inputs, inputs that share a hash modulo, and every string escape the `.drv` format has |
| output paths | as a real build of each derivation reports them, with each output's NAR hash |
| content-addressed source paths | with and without references, as the daemon registers them |
| NAR reads | a built output's NAR, streamed back, hashes as the bytes its build wrote |
| early cutoff | a rebuild with the same bytes re-addresses to the path it had, sending no NAR bytes |
| cancellation | a build whose future is dropped stops its builder, and its output never appears |
| holds | a held path survives a delete until the hold is dropped |
| net zero | a build gains the store exactly the paths its trace names as added |
| roots | a rooted manifest keeps what it names through a collection |
| push | an asserted output is refused; a built one is uploaded and reads back |
| executors | the owned sandbox and one derivation per unit give the same output paths |
| confirmation | an asserted output rebuilt in its own family with its bytes is confirmed |
| fallback | where the kernel refuses a user namespace, the engine falls back to derivations |
| Ctrl-C | an interrupted build leaves no process running and no root |
| trust | the daemon reports the user as untrusted |

The details each check holds:

- **Output paths.** One derivation is built alike in all three runs, and the VM test checks that
  their reports agree on it.
- **Content-addressed source paths.** A path computed wrong is refused, and an output that refers to
  itself is refused as a source.
- **Early cutoff.** A unit rebuilt from a changed derivation with the same bytes re-addresses to the
  path it had, so its dependent's `.drv` is the one already there and its output is valid with
  nothing built. A changed output gives a new address and a dependent that has to build. An output
  that refers to itself is refused, naming it, and nothing is registered for it.
- **Holds.** A unit built as a derivation while its `.drv` is deleted between its add and its build,
  and its output between its build and the read that re-addresses it, still builds, and both paths
  stay. Every idle pooled connection is retired at each point. The CLI transport holds through
  `nix-store --serve --write`.
- **Net zero.** A build of units new to the store, under each executor, gains the store exactly the
  paths its trace names as added. Deleting those, as a benchmark job deletes its own, leaves the
  store with the paths it had before, on the CLI and the daemon socket.
- **Roots.** A manifest rooted through an indirect root keeps itself and everything it names through
  a collection that takes an unrooted control added the same way. Of three root generations in a
  worktree that keeps two, the oldest's own paths are collected. A deleted worktree's dangling root
  goes, taking only what nothing else roots. In the warm manifest, an output hit again stays and an
  expired one is collected; over `ssh-ng` the root is refused.
- **Push.** An asserted output is refused and stays out of the cache. A built one is uploaded to a
  local binary cache, and the implementation's own `nix store verify` reads it back.
- **Executors.** The overhead fixture's empty output, a unit reading it, a unit writing everything a
  builder sees, and a fixture crate compiled at opt-level 0 give the same output path from the owned
  sandbox as from one derivation per unit. The owned sandbox starts as the untrusted user.
- **Confirmation.** One rebuilt with other bytes isn't confirmed, and an action in another family is
  refused.
- **Fallback.** In a process the kernel refuses a user namespace, the engine falls back, says why,
  and gives the same outputs.
- **Ctrl-C.** A build interrupted while a unit runs, through either executor, leaves none of the
  unit's processes running, and the output its build held isn't a root.
- **Trust.** The daemon reports the user as untrusted on the socket and on the far side of `ssh-ng`.

The owned sandbox binds its inputs from the machine's own store, so the executor, confirmation,
fallback and Ctrl-C checks run on the socket and the CLI; over `ssh-ng` the derivations alone run.

### What each daemon answers an untrusted user

From the runs on the socket and over `ssh-ng`:

| Operation | CppNix 2.35.3 and Determinate Nix 3.24.2 | Lix 2.95.4 and 2.96.0 |
| --- | --- | --- |
| Add a content-addressed path, with references or without | accepted when the address reproduces | the same |
| Add a `.drv`, then build it | accepted | the same |
| Build an input-addressed derivation it's sent whole | refused, whether or not it's in the store | the same |
| Register an indirect root | accepted | the same |
| Collect garbage | accepted | the same |
| Make a permanent root on the daemon's side | refused on the socket, accepted over `ssh-ng` | no such operation |

Shikumi relies on the first five, which are checks; the last two rows are notes. A permanent root
goes through over `ssh-ng` on CppNix and Determinate Nix because their `nix-daemon --stdio` runs
operations itself, as trusted, against the daemon behind it, which still judges each path it's sent.
Shikumi makes the link and registers an indirect root instead, the same on every implementation.

### Showing the checks fail

The harness exits non-zero when any value differs. `--perturb <case>` alters one case's computed
values, and `--remove readdressing` or `--remove root` leaves that step out, to show the checks fail.
A run that can't write its report, as on a full disk, exits 2 naming the stream and why, after its
own error.

Each run marks its work directory unfinished until it ends. A run that finds an earlier run's mark
fails its `earlier-run` check, naming that run's transport, so a failure an earlier run left behind
in the same work directory reads as such.

### The VMs

| VM | Memory | Disk |
| --- | --- | --- |
| the socket's | 6 GiB, since the memory root's case runs only there and needs the reserve, its margin and four runs' room available while rustc runs | 1536 MiB |
| the CLI's and `ssh-ng`'s | 2 GiB | 1536 MiB |

Each VM prints its guest's memory peak beside its report. The disk holds the most a run keeps on it
at once, its Rust cases' work directories together, with room to spare.

The VMs keep no core dumps. The CLI's wrong-address case has `nix copy` add a path that all four
abort on, by design, and that process's core would fill the disk; the crash is still logged.

The checks need KVM, so they don't run on macOS. The Determinate Nix build leaves out its wasm
builtins, Sentry and OpenTelemetry, none of which touch the store.
