# Shikumi's cache

What the owned sandbox makes and downloads lives in a cache of Shikumi's own, one per user, which a
build reads and writes without the daemon. Each output has a stable name there that editors and
executables can hold, and the cache stays within a bound read from the machine.

How it works: [Shikumi's cache](../architecture/cache.md).

| Capability | Status |
| --- | --- |
| Shikumi's cache: a front tier in memory, a disk tier, stable names and eviction | Current; verified on NixOS only |

The front tier holds each build's outputs where its runs left them, in the memory root when they ran
there. The disk tier, under `$XDG_CACHE_HOME/shikumi`, holds copies the owner lands there, and every
worktree's incremental sessions rest beside it.

## Stable names

Each output has a stable name in the cache, which everything outside a build names: an executable's
place under `.shikumi/bin`, and the paths a project model lists. Two builds that make one output
leave one copy and one name.

## Bound and eviction

| Property | Value |
| --- | --- |
| disk tier's bound | the smaller of a tenth of its filesystem and half of what's free counting its own bytes, read from the machine |
| evicted first | the least recently used |
| never evicted | what a registered worktree's kept generations list |
| an evicted output the store holds | becomes the store's |
| landing and eviction | only while none of the user's builds runs |

## When a version starts over

A new version of Shikumi can start a generation: a cache, a state and roots of its own, which no
other generation reads or removes. A user's first build of it starts cold, and says so once. Older
versions keep working beside it, with what they built.

## What isn't supported

- A cache on a network home directory. The cache's locks and renames have to be one machine's.
- One worktree used from two hosts at once.

Shikumi doesn't detect either.

## When it can't

A copy that fails its check against its record is forgotten and its unit runs again. A disk that
fills leaves the rest in the front tier, naming the filesystem, and fails nothing. A build's trace,
and its owner's, name every store path the build added, held and rooted, so a reader can check that
no output whose home is the cache reached the store.
