# Roots and state

Each worktree keeps its live outputs rooted while the rest goes to the daemon's collection, and a
shared warm manifest keeps recently used outputs alive for every worktree. What Shikumi knows about
its outputs lives in one per-user state database that concurrent commands share safely.

How it works: [roots and state](../architecture/roots-and-state.md).

| Capability | Status |
| --- | --- |
| An action index of the outputs units gave | Current |
| Root generations per worktree | Current |
| Eviction through a shared warm manifest | Current |
| The scheduler that records warm hits | Accepted target |
| The action index's binary cache side | Accepted target |

## Action index

Each unit's derivation names the content-addressed output it gave, whichever executor ran it, so a
build reuses an output without running anything once a hold says the store still has it. The index
is local; the cache side is a target.

A no-op build whose plan came from its cache, and whose outputs are the worktree's newest
generation, rooted and on disk, asks the local daemon nothing. Any other build asks the store one
query before it runs a unit. A row whose output the store has lost goes at the warm manifest's next
refresh.

## GC roots

Each worktree's live outputs stay rooted through one manifest per build, kept as a bounded number of
generations under the worktree's `.shikumi/g2/roots/`. `shikumi build` writes one generation per
build.

- Concurrent writers in one worktree never lose or tear a generation.
- A worktree moved or copied has its root registered again by its next build.
- Deleting a worktree releases what only it rooted to the daemon's next collection.
- A build that changes a few outputs re-adds little, since a large set is a tree of manifests.
- Roots go through the local daemon only: a root is a link on the daemon's machine, so over `ssh-ng`
  it's refused.

## Eviction

Nix GC has no notion of least recently used, so Shikumi keeps a warm manifest of the outputs any
worktree used recently, with its own last-used times in the per-user state database. An output stays
rooted until it goes unused for the expiry, then the daemon's next collection can take it. Each
refresh also drops the action index's rows whose output the store has lost. The mechanism is
current; the scheduler that records hits isn't built.

## State

Provenance records and last-used times live in one per-user state database, which concurrent
commands in any worktree write without losing each other's writes. Within a command, writes queued
together commit together, each rolling back alone if it fails. A newer Shikumi opens an older
database by migrating it, and an older one refuses a newer database.

| A commit of | After a power cut |
| --- | --- |
| a provenance record, a record carried or confirmed, an eviction, or where the cache holds a path | on disk before it's reported committed |
| anything else, such as the action index, source reads, kept sessions' records, last-used times or the worktree registry | can be lost, costing a miss; the database stays whole |
