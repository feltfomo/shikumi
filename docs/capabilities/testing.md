# Testing Shikumi itself

Shikumi's own behavior is tested in the tool that owns it: Nix in pure Nix, Rust under nextest.
Every store path Shikumi computes, and what its transports, cutoff and roots do, is checked against
every supported Nix implementation in a VM of its own, as a user the daemon doesn't trust.

| Capability | Status |
| --- | --- |
| Nix evaluation and module behavior tested in pure Nix with nix-unit and flake checks | Current |
| Rust behavior tested with nextest | Current |
| Store paths, transports and cutoff conformance-tested against all three | Current |
| Benchmark fixtures, in [the benchmark harness](../bench/README.md) | Current |
| Shikumi run on mainstream distributions, each with Nix installed its users' way | Current |

[The root AGENTS.md](../../AGENTS.md#the-checks) lists every check of the gate. How the transports
and the derivation crate the conformance checks hold work is in [the store
transport](../architecture/store-transport.md) and [derivations and early
cutoff](../architecture/cutoff.md).

## Declarations and the registry

The gate's `nextest` check runs every workspace test, the checker's included. Its `declarations`
check runs the declaration layer's nix-unit tests against fixture repositories and in each module
system.

The `registry-no-builds-*` checks, one per Nix implementation, hold the declarations each
implementation serializes from those fixtures to one tracked reference. The checker's tests hold
what those declarations give: the document and the rendered findings. For a fixture whose
declarations fail to evaluate:

- each implementation's failures have to classify as one tracked reference;
- every project evaluated beside the others on one core has to match it evaluated alone;
- a fault planted in a copy of the layer has to come back as a Shikumi bug.

`registry-cli` and `registry-worktrees` run the packaged `shikumi` on them, and
`declarations-reference` holds the generated reference page to the vocabulary.

## Store conformance

Status: current.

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
| content-addressed source paths | with and without references, and a file by its own bytes' hash, as the daemon registers them |
| NAR reads | a built output's NAR, streamed back, hashes as the bytes its build wrote |
| a sandboxed fetch | a crate's download gives the same bytes at the same path from Shikumi's own sandbox as from the daemon |
| early cutoff | a rebuild with the same bytes re-addresses to the path it had, sending no NAR bytes |
| cancellation | a build whose future is dropped stops its builder, and its output never appears |
| holds | a held path survives a delete until the hold is dropped |
| open files | a path nothing roots survives a delete while a process has it open |
| no connection | a build with no source to add opens none before it returns, cold, unchanged, edited or after a collection |
| net zero | a build gains the store exactly the paths its trace names as added |
| roots | a rooted manifest keeps what it names through a collection |
| push | an asserted output is refused; a built one is uploaded and reads back |
| executors | the owned sandbox and one derivation per unit give the same output paths |
| confirmation | an asserted output rebuilt in its own family with its bytes is confirmed |
| fallback | where the kernel refuses a user namespace, the engine falls back to derivations |
| Ctrl-C | an interrupted build leaves no process running and no root |
| daemon settings | an output is built here only where the restarted daemon sandboxes its build |
| trust | the daemon reports the user as untrusted |

The details each check holds:

- **Output paths.** One derivation is built alike in all three runs, and the VM test checks that
  their reports agree on it.
- **Content-addressed source paths.** A path computed wrong is refused, and an output that refers to
  itself is refused as a source.
- **A sandboxed fetch.** Each VM serves crates.io's download host itself, and its name resolves only
  through the VM's own resolver. A download the sandbox runs has to find the host, check its
  certificate and pass over the user's `.curlrc`. The same download with a CA bundle that doesn't
  hold the certificate is refused.
- **Early cutoff.** A unit rebuilt from a changed derivation with the same bytes re-addresses to the
  path it had, so its dependent's `.drv` is the one already there and its output is valid with
  nothing built. A changed output gives a new address and a dependent that has to build. An output
  that refers to itself is refused, naming it, and nothing is registered for it.
- **Holds.** A unit built as a derivation while its `.drv` is deleted between its add and its build,
  and its output between its build and the read that re-addresses it, still builds, and both paths
  stay. Every idle pooled connection is retired at each point. The CLI transport holds through
  `nix-store --serve --write`.
- **No connection.** Each build reaches the daemon through a socket that counts its connections, on
  the daemon socket's run alone. The worktree's owner, which does connect, is held back until
  they're counted.
- **Net zero.** A build of units new to the store, under each executor, gains the store exactly the
  paths its trace names as added. Deleting those, as a benchmark job deletes its own, leaves the
  store with the paths it had before, on the CLI and the daemon socket.
- **Roots.** A manifest rooted through an indirect root keeps itself and everything it names through
  a collection that takes an unrooted control added the same way. Of three root generations in a
  worktree that keeps two, the oldest's own paths are collected. A deleted worktree's dangling root
  goes, taking only what nothing else roots. Over `ssh-ng` the root is refused.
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
- **Daemon settings.** On the CLI's machine, after everything else, the daemon is restarted
  sandboxed, unsandboxed, `relaxed`, with a file added to its sandbox and with a symlink added.
  Each time, what the restarted daemon reads the setting as is checked first. A build's outputs are
  built here only where it was sandboxed with nothing added. Otherwise the build and a confirmation
  both say why. A Rust workspace builds without a sandbox.
- **Lifting a refused push.** From a fresh state database, a push of outputs the store already held
  is refused, and confirming what the refusal lists, in its order, lets the same push through.
- **Trust.** The daemon reports the user as untrusted on the socket and on the far side of `ssh-ng`.

The owned sandbox binds its inputs from the machine's own store, so the sandboxed fetch and the
executor, confirmation, fallback and Ctrl-C checks run on the socket and the CLI; over `ssh-ng` the
derivations alone run.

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

The harness prints its report on stdout as JSON, every check with Shikumi's value beside the
daemon's. Its schema is [report.schema.json](../../crates/conformance/schema/report.schema.json),
and the gate's VMs and the platform matrix read it.

### Showing the checks fail

The harness exits non-zero when any value differs. `--perturb <case>` alters one case's computed
values, and `--remove readdressing` or `--remove root` leaves that step out, to show the checks
fail. A run that can't write its report, as on a full disk, exits 2 naming the stream and why, after
its own error.

Each run marks its work directory unfinished until it ends. A run that finds an earlier run's mark
fails its `earlier-run` check, naming that run's transport, so a failure an earlier run left behind
in the same work directory reads as such.

### The VMs

[nix/conformance.nix](../../nix/conformance.nix) sets each VM's memory, in `transports`, and its
disk, in `virtualisation.diskSize`, with the reason for each size beside it. The socket's VM is the
largest in both, since the memory root's case runs only there and its run builds the most.

Each VM prints its guest's memory peak beside its report.

The VMs keep no core dumps. The CLI's wrong-address case has `nix copy` add a path that all four
abort on, by design, and that process's core would fill the disk; the crash is still logged.

The checks need KVM. The Determinate Nix build leaves out its wasm
builtins, Sentry and OpenTelemetry, none of which touch the store.

## The platform matrix

Status: current.

How it works: [the platform matrix](../architecture/harnesses.md#the-platform-matrix).

The gate's VMs are all NixOS, which sets up the daemon, its units and its build users itself. The
platform matrix runs Shikumi on distributions where Nix is one package manager among others, each
installed the way its users install it, so what a machine shows is what those users get. Its
machines are [nix/platforms/machines.nix](../../nix/platforms/machines.nix), each distribution once
and each install route at least once, with what each is there to settle beside it.
[Where it runs](where-it-runs.md) records what each machine showed.

Each machine boots its distribution's own image, pinned by hash. Arch's is built from the Arch
Linux Archive's dated bootstrap tarball and that day's packages, since the Archive keeps no cloud
image. The machine has no network: every installer and every file it would fetch is pinned and
served from a disk of the machine's own, and the install runs offline through the installer's own
steps. Shikumi then comes into the machine's store through that machine's Nix, from a binary cache
on another disk.

### What each machine checks

Every check runs as a user the daemon doesn't trust, through a login shell, so it has the PATH the
route gave that user. The conformance checks run on each transport the machine has, and the escape
tests where the owned sandbox starts. The fallback is judged from the no-op's first build. The
machine result's schema is [result.schema.json](../../crates/platforms/schema/result.schema.json),
and its names are these.

<!-- shikumi-platform reference --write . generates what follows -->

The checks, one step each:

| Name | Meaning |
| --- | --- |
| `conformance-cli` | the conformance harness through the Nix CLI |
| `conformance-socket` | the conformance harness on the daemon's socket |
| `conformance-ssh` | the conformance harness over ssh-ng |
| `sandbox-escape` | the owned sandbox's escape tests, their leaky controls among them |
| `sandbox-fallback` | a build where the owned sandbox can't start falls back to derivations, saying so once |
| `registry` | the registry checks that run without builds |
| `no-op` | a no-op build takes its guards, and a moved worktree or a deleted output takes the full path |

The fault each check's fault boot plants:

| Check | Fault |
| --- | --- |
| `conformance-cli` | `--perturb no-inputs --cases-only`: one derivation case's computed values drift, and the run stops after the derivation cases |
| `conformance-socket` | `--perturb no-inputs --cases-only`: one derivation case's computed values drift, and the run stops after the derivation cases |
| `conformance-ssh` | `--perturb no-inputs --cases-only`: one derivation case's computed values drift, and the run stops after the derivation cases |
| `sandbox-escape` | the attacks lose the busybox each one runs |
| `sandbox-fallback` | user namespaces are turned off, and the build's line saying it fell back is taken out |
| `registry` | one tracked reference gains a line |
| `no-op` | the deleted output is left in place |

The daemon's modes:

| Name | Meaning |
| --- | --- |
| `process-per-connection` | a process is started for each connection |
| `fork-per-connection` | the listening daemon forks itself for each connection |
| `other` | the connection was served in a form the probe doesn't know |
| `none` | there's no daemon socket |

How a check ends:

| Name | Meaning |
| --- | --- |
| `pass` | the check held |
| `fail` | the check didn't hold |
| `skipped` | the check doesn't apply to this machine |

<!-- shikumi-platform reference ends -->

Each machine's report holds the facts its result's schema names, and every check's output and
stderr stay in the result beside it.

### Showing the checks fail

After its run, each machine boots once more for each check, from its installed disk, with the fault
the table above gives planted in that check alone. Each has to fail its check, naming it, where the
check passed without it, or the machine fails. A conformance check fails it where its planted case
fails with the fault and passes without it, whatever else that check failed. A check the machine
skipped as not applying, such as the socket's without a daemon, gets no fault boot, and its fault
is skipped with it.

Every boot has a bound from what its steps take, and the guest says on the console as each check
starts. A boot past its bound is stopped, and the machine fails naming the check it stopped in.

### Running it

The matrix is the flake's `legacyPackages.x86_64-linux.platforms`, outside `checks`, so neither
the gate nor `nix flake check` runs it. It needs a Linux host with KVM.
[Contributing](../guides/contributing.md#the-platform-matrix) says how to run one machine or all of
them, and what a run leaves behind.
