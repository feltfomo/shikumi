# Execution

Two executors run the same actions, and a language backend never knows which one ran a unit. The
owned sandbox runs the edit loop on a developer's machine, and one derivation per unit gives the
built, shareable outputs everything else needs. A build never waits on the store for what it made,
and a trace records where its time went.

How it works: [execution](../architecture/execution.md).

| Executor | Runs | Its outputs |
| --- | --- | --- |
| The owned sandbox | the edit loop on a developer's machine | asserted, local only |
| One derivation per unit | confirmation, CI, the push path and remote builders | built, shareable |

| Capability | Status |
| --- | --- |
| Both executors behind one action record | Current |
| One derivation per unit | Current |
| A build that never waits on the store for what it made | Current |
| An owner's keeps at once, its landing and eviction off every build | Current |
| Every unit as a derivation on macOS | Current, unverified on macOS |
| Build traces | Current |
| Affected query, dependency queries, "why did this rebuild" | Accepted target |

The build's capabilities hold whichever executor ran a unit. The conformance checks build the same
actions with both on every implementation, each from an empty start, and compare the bytes; for Rust
that's a generated workspace whose test binaries then run.

The owned sandbox, its scheduling, the memory root and Shikumi's cache have parts of their own:
[the owned sandbox](sandbox.md), [scheduling](scheduling.md), [the memory root](memory-root.md) and
[Shikumi's cache](cache.md).

## One derivation per unit

The daemon builds each unit in its own sandbox, and its output is re-addressed by content. Batched
derivations aren't provided.

## macOS

There's no per-unit sandbox on macOS, since no Seatbelt profile provides one, so every unit runs as a
derivation there.

## Stopping a build

| Stop | What's kept |
| --- | --- |
| the first Ctrl-C | compilers stop at once; what had finished is saved, its outputs handed to Shikumi's cache and its sessions kept, and the next build reuses them |
| a second Ctrl-C | nothing: every unit's processes are killed, and the daemon stops its builds and drops what the build held |
| killed outright, or a power loss | everything but its own unsaved work, and never a row naming an output whose bytes aren't there |

## Never waiting on the store for what it made

A build asks the daemon only about store paths: its toolchain, its added inputs, its derivations, the
outputs whose home is the store, and a generation write whose store part changed. What the owned
sandbox makes goes to Shikumi's cache, read and written without the daemon. It reaches the store only
when something asks the store for it: a unit built as a derivation, for its inputs, or a
confirmation.

While a build's compilers run, Shikumi writes nothing of its own beyond starting each unit and handing
its output back. Its hand-over, state records and kept sessions wait until its units are done, and
the worktree's ingest owner keeps the sessions as soon as it starts, beside whatever compiles.
[The hand-over](../architecture/execution.md#the-hand-over) says how.

## Traces

Every build can record where its time went, in JSON lines with a published schema,
`crates/trace/schema/trace.schema.json`, whose steps are the ones a benchmark record's buckets name.
Traces are maintained product. A trace records:

- the time each part took: evaluation, `.drv` writing, store round trips, holds, sandbox setup,
  compiling and linking, per unit;
- which executor ran each unit, or that it was reused;
- what let each step start: the steps whose data it needed, or the resource it queued for, and each
  resource a unit held and when;
- each time one of the build's runtime workers parked and came back, whether it blocked and what
  woke it,
  and each input the build's gatherer took;
- in its build line, every store path the build added: the sources and derivations it sent, the
  outputs it published or had built, and its roots' generation, so whoever ran it can delete them
  once nothing needs them;
- the outputs it handed Shikumi's cache.

A build that fails still writes its trace, ending in a failed line that names what it added before it
stopped, and a benchmark job deletes those as it deletes a finished build's. So does a build whose
trace breaks the trace's rules: its trace is its header and that failed line alone. The lines are described
in [the contracts](../architecture/contracts.md#the-build-trace).

## Queries

Given a change, the affected query reports every unit, test and verb it affects, and scopes a gate to
them. The other queries are dependencies, reverse dependencies, and why a unit rebuilt.
