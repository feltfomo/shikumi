# Roots and state

Each worktree keeps its live outputs rooted while the rest goes to the daemon's collection. What
Shikumi knows about its outputs lives in one per-user state database that concurrent commands share
safely.

How it works: [roots and state](../architecture/roots-and-state.md).

| Capability | Status |
| --- | --- |
| An action index of the outputs units gave | Current |
| Root generations per worktree | Current |
| A record of every path Shikumi puts in the Nix store | Current |
| The action index's binary cache side | Accepted target |

## Action index

Each unit's derivation names the content-addressed output it gave, whichever executor ran it, so a
build reuses an output without running anything once a hold says the store still has it. The index
is local; the cache side is a target.

A no-op build whose plan came from its cache, and whose outputs are the worktree's newest
generation, rooted and on disk, asks the local daemon nothing. Any other build asks the store one
query before it runs a unit. A row whose output a build finds gone
is forgotten.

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

## The record of store paths

Every path Shikumi puts in the Nix store is recorded before it's added, so a build that dies at any
point leaves nothing there that Shikumi can't name.

## State

Provenance records and last-used times live in one per-user state database, which concurrent
commands in any worktree write without losing each other's writes. Within a command, writes queued
together commit together, each rolling back alone if it fails. Versions of Shikumi in one generation
share the database, and one of another generation keeps its own.

| A commit of | After a power cut |
| --- | --- |
| a provenance record, a record carried or confirmed, an eviction, where the cache holds a path, or a path about to be added to the store | on disk before it's reported committed |
| anything else, such as the action index, source reads, kept sessions' records, last-used times or the worktree registry | can be lost, costing a miss; the database stays whole |
