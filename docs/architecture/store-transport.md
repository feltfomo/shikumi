# The store transport

All daemon access goes through one trait, `StoreTransport` in `crates/transport/`, with two
implementations; the trait and both are current. Every operation takes a batch and is async, so one
runtime can drive builds, queries and adds side by side: adding `.drv` files, adding
content-addressed sources, building outputs, querying validity and path info, and registering roots.
Every operation but `read_nar` takes a batch because each call costs something: a process for the
CLI and a round trip for the worker protocol. So a caller never loops over single paths.

What it gives you: [the store transport](../capabilities/store-transport.md).

Reading a valid path's NAR is the one per-path operation, because both the CLI and the protocol
stream one NAR at a time. A NAR is streamed both ways, so memory holds what's in flight rather than
the batch, and a NAR reader opens nothing until it's read, so a batch of them holds one connection
at a time. A NAR read from the store is held to the size and hash the daemon recorded, hashed a
batch at a time on the data-parallel pool rather than on the runtime worker that reads it.

## What a build answers

A build answers for each target apart: its output paths, what the store did for it, and what its
builder printed. A check build, which runs a target's builder again, answers whether the bytes were
the same, and what it printed.

- **What was done** is one of three. The store built the target for this request, took it from a
  substituter, or had it already. Only the first ran anything, so only it can vouch for a sandbox.
  A store that says nothing of a target counts as having had it.
- **The log** is the target's own lines, both the builder's streams in the order the daemon read
  them. It's kept from its first line up to 1 MiB, and says how many lines it dropped past that. The
  daemon sends each build's lines under an activity that names its `.drv`, so builds that run
  together don't mix. That holds whatever the daemon's own log settings are.

The first line of a derivation's log is [the build's
own](provenance.md#what-a-build-says-of-itself), which the engine reads and never shows.

A failed target still fails the request, in the daemon's words with its last 25 log lines, less that
one.

A build holds each log only until its unit is done. What that costs grows with the units building at
once, never with the plan.

## Worker protocol

`WorkerStore` works over the local daemon's unix socket or `ssh-ng`, which runs `nix-daemon --stdio`
on the far side as Nix's own client does. It offers protocol 1.37 and speaks what the daemon
answers: 1.37 with CppNix and Determinate Nix, and 1.35 with Lix, which froze the protocol at the
Nix 2.18 level. It's how the core talks to the daemon.

### Batches

`.drv` files and sources go in one `AddMultipleToStore` stream per batch, references first, each
with its content address, so the daemon re-derives every path it's sent. While one source's NAR
streams, the next ones are opened, so a batch of small re-added outputs doesn't pay a round trip
each in series. Validity and builds are one request per batch. Path info has no batched request, so
a batch's requests are written back to back while the replies are read.

A large batch of either is split across the connections the pool has open, and onto new ones only
when it's large enough to win back their handshakes, which an edit's few hundred paths never are.
Each cost grows linearly with its batch.

### Connections

It owns its connections: two bounded pools of long-lived ones, one for operations and one for NAR
reads, so an add whose sources are NARs read from the same store can't wait on itself. A store opens
no connection until it's opened or first used, so a command that needs no daemon starts none.

Opening it opens the three connections a build takes first side by side, two for operations, one
of which the build's hold keeps for itself, and one for NAR reads, and returns once they're open.
The rest of the operations pool, a connection for each slot, opens side by side in a task the store
owns, off the build's path, and ends when the store drops, closing every connection it
was still greeting. An operation that finds no idle connection while that task still has greets
pending waits for the next one to open rather than greeting its own. So none of the operations a
build's ready units run at once, nor its hold, nor its first add or re-add, pays a handshake on the
runtime worker that issues them, and the build waits on three handshakes, not the whole pool's.
On Lix a handshake is a daemon process of its own on every platform (`daemonLoopForSocket` in Lix
2.95.4 `lix/nix/daemon.cc` re-executes itself for each).

A build that keeps its trace ends by reading which daemon process served each connection it opened,
from the processes procfs lists, as the last step before its build line, a `daemon-read` step of
its own. A build that keeps no trace reads nothing of procfs, and the worktree's ingest owner reads
the same way, only for a trace of its own.

A process serves the build when it's `nix-daemon` and names the build's own pid, in either form the
pinned implementations give a connection's process. Lix 2.95.4 and 2.96.0 start it as
`nix-daemon --for <pid>`, or rewrite a socket-activated instance's argument to `--for` and the pid
(`lix/nix/daemon.cc`). CppNix 2.35.3 and Determinate 3.24.2 fork it and write the pid over its
first argument, so it reads `nix-daemon <pid>` (`src/nix/unix/daemon.cc`).

Each serving process is read for its start tick, its threads' time on a CPU and waiting for one, and
its scheduling class. A process can hold more than one store to a daemon, as the conformance
harness's memory child holds its own beside each build's, and the daemon serves the process with a
process for every one of their connections. So the process keeps one list of every connection it
has open to a daemon here, which a connection joins once it's greeted and leaves as it's dropped.

A store's read matches that whole list to the processes found, by order of opening and start, and
names only its own connections' processes. It matches only where the list and the processes found
agree in number and none was unreadable; otherwise each connection says it had no process told
apart. A daemon process in none of these forms is counted apart, so a reading that found none says
the daemon's form wasn't one it reads.

A connection is reused only after an operation finished cleanly. An error, or a dropped future,
closes it, and the daemon interrupts whatever it was doing for that connection, a running build
included. A daemon error comes back in the daemon's words with its last log lines.

## CLI

`CliStore` always works and is the conformance oracle.

- `.drv` files go through `nix derivation add` in the JSON dialect of the implementation on the
  PATH, each starting as soon as its own inputs are added, and each implementation checks the output
  paths it's given against its own.
- Sources go through a throwaway local binary cache whose `.narinfo` carries the references and the
  content address, and `nix copy --from`; no other CLI command adds a path with references.
- Builds, validity and path info use `nix-store` with many paths per invocation, NARs come from
  `nix-store --dump`, and roots from `nix-store --realise --add-root`.
- A build reads its answers from `nix-store`'s structured log, `--log-format internal-json`,
  through `shikumi-nixlog` in `crates/nixlog/`. A target counts as built only by its own build's
  start there. A failure says what the command prints without the structured log.

## A third implementation

Lix plans to replace the legacy protocol with Cap'n Proto RPC once that's stable. When it does, that
becomes a third implementation of the same trait. The core owns global concurrency: a pool of
long-lived connections and one set of build slots. It doesn't rely on the daemon's `max-jobs`, which
is counted per connection.

## Trust

Shikumi works as an untrusted daemon user. Adding `.drv` files, building them, adding
content-addressed paths with references, reading NARs, registering indirect roots and collecting
garbage all work untrusted. The conformance checks prove each with an untrusted test user on every
implementation, through both transports and over `ssh-ng`, where the far side's user is untrusted
too.

A path whose content address doesn't reproduce it is refused on every implementation. The daemon
checks it for an add through the worker protocol, and `nix copy` refuses one without references
before it reaches the daemon. Shikumi never sends a derivation whole for the daemon to build, which
every implementation refuses for an input-addressed one from an untrusted client; it adds the `.drv`
and builds that. [The testing capability
page](../capabilities/testing.md#what-each-daemon-answers-an-untrusted-user) lists each
implementation's answers.

Two things will need the machine's admin, and the design has the core detect and report each
instead of failing silently; neither is built:

- **Substitution** from a Shikumi cache needs the cache in `trusted-substituters` and its key in
  `trusted-public-keys`.
- **Remote builders** need input-addressed inputs that don't verify themselves (toolchain context
  outputs, Shikumi's builders, locally built tools) to be signed. Shikumi signs them with a key the
  remote's admin adds to `trusted-public-keys`. Content-addressed and fixed-output paths need no
  signature.
