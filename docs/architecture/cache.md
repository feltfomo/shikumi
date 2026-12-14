# Shikumi's cache

The outputs the owned sandbox makes, and the session snapshots its runs publish, live in a cache of
Shikumi's own, one per user, which a build reads and writes without the daemon. The store keeps what
Nix builds and what something asks the store for. Every cached output is still addressed as a store
path, so a cached output and its store copy, when it has one, are the same bytes under the same name.

`CacheDir` in `shikumi-state` owns the layout, and the engine's `cache` module owns what happens
there.

What it gives you: [Shikumi's cache](../capabilities/cache.md).

```mermaid
graph LR
  run["run directory"] -->|hand-over, a rename| front["front tier<br/>handed/ in the memory root"]
  front -->|owner's landing: copy, hash, sync, rename| disk["disk tier<br/>named/&lt;base&gt;"]
  front -.->|until landed: a link| disk
  disk -->|eviction, if the store holds it| store["the store's copy"]
  front -->|asked for: a publish| store
  disk -->|asked for: a publish| store
```

| Part | Where | What it holds |
| --- | --- | --- |
| Front tier | the state directory's `handed/`, in the memory root when the run was | each build's run directories, moved whole at its hand-over, until the owner lands them |
| Disk tier | `$XDG_CACHE_HOME/shikumi/outputs-v1/named/` | one entry per path, at its stable name: a landed copy, a snapshot's NAR file, or a link to the front tier's copy |
| Leases | `outputs-v1/leases/` | one locked file per reader, listing what it reads |
| Locks | `outputs-v1/locks/` | one lock per path, held to land it or make its name |
| Landing | `outputs-v1/landing/` | copies and names being made, under temporary names |
| Rows | the state database's `cached` table | per path: its kind, NAR hash and size, references, the stats of its copy, and its front-tier copy until it lands |

## One home per output

An output's provenance record names its home, the cache or the store, and a build looks in that one
place. One read of the state database resolves it for every reader, the walk and the warm manifest's
refresh alike. It's the record's home where there's a record, and otherwise the cache where the path
has a row, as a node or a snapshot does, and the store where it doesn't.

The hand-over writes the cache, and the derivation executor, a confirmation among its builds, writes
the store. The state database's migration gives the store as home to every record that has none,
and an action row whose output has no record reads as the store's too, so no worktree needs an import. A home changes only by eviction of an output
the store holds, or by a confirmation, which makes the built output the one the index names.

While the home is the cache, a copy in the store is an export: the store takes it only if its bytes
give the hash it was addressed with, and nothing reads it as the record. A found output whose home is
the cache is usable when its row's copy holds its recorded stats, which costs a stat. One whose home is
the store is usable when the build's hold says it's valid, in the request the build makes for its
inputs anyway.

The warm manifest's refresh, and the walk's forgetting of a row whose output it couldn't use, ask the
store only about store-homed outputs: a cache-homed row goes only at eviction.

## Stable names

Everything outside a build that names an output names its stable name in the disk tier: an
executable's place under `.shikumi/bin`, and the paths a project model lists. It's made when something
outside a build names the output, as a link to the front tier's copy. It becomes the landed copy itself
when the owner lands it, by a rename a reader never sees half done.

The name is the output's store path's base name, so a path an editor holds never comes to mean other
bytes. Two builds that name one path take its lock and name it once.

## Trust

A copy is checked before anything rests on it.

- Bound from either tier, its stats are checked against its row first. A stat holds a file's size,
  times to the nanosecond, inode, device and mode, and any write moves its ctime, so a copy written
  since its row fails and its unit runs again.
- A landing hashes the copy as it makes it, against the hash the output was addressed with.
- A seed hashes a snapshot's file as it unpacks it, against the hash in its row, and a mismatch forgets
  the snapshot and the unit goes on unseeded.

"The cache never lies" holds: a local output is asserted, stays on the machine, and nothing
local is shared.

## Leases

Each reader of the cache holds one lease, which grows as it reads. A build's walk and every lookup its
units make add to the build's, which it holds until its units are done, and a publish or a seed holds
one of its own while it reads. A hand-over leases its own directory in the front tier until its rows
are in.

A lease is one file for its holder, listing what it holds, locked before it's renamed into `leases/`.
So a lease found there is whole, and one whose lock is free was left by a holder that's gone and is
removed.

A reader reads its rows, and adds the paths that have one to its lease, under the leases directory's
shared lock. Every release of a copy, a landing's rename and record or an eviction's forget, happens
under its whole lock with the live leases read. So a release either comes first and the reader finds
where the copy went, or sees the lease and keeps the copy the reader found. A copy a lease names isn't
landed or evicted; a later owner tries again.

## Landing

The owner lands the front tier's outputs in the disk tier as part of
[the memory root's upkeep](memory-root.md#the-upkeep), in its lane, a batch a step, one output for each
of the data-parallel pool's threads, only while none of the user's builds runs. With no memory root
the front tier is on disk, and the upkeep does only this, the eviction and the cache's sweep. It does
them under the build lock and upkeep lock the cache holds then, so every output still ends in the disk
tier, under its bound, and one user's owners never land at once.

Under the batch's paths' locks it reads their rows again. Then, side by side, it checks each copy's
stats and copies it under a temporary name in a directory of its own in `landing/`, while hashing it,
a tree by streaming its NAR into a restore of it. A writer's directory there is locked while the
writer lives, and made under a lock the cache's sweep takes whole, so the sweep never takes what a
live writer is making.

Each copy that holds its hash is synced in the thread that made it: every file and directory of it,
deepest first, a symlink through the directory holding it. Nothing syncs the whole filesystem, which
would wait on every other program's writes. The landing says, for each landed copy, how many entries
it synced before its name, and that no whole-filesystem sync ran. The count says the landing reached
each sync, not that the kernel wrote it.

Then it renames each copy to its stable name, syncs the names directory so the renames are on disk,
and only then records the batch landed, in one commit, and removes the front-tier copies. A crash
before the rename leaves a temporary name no row points at, and one between the rename and the record
leaves a stable name no row points at. The cache's sweep removes both, so no crash leaves a row
without its bytes.

Every copy reaches its stable name the same way, a snapshot's file and a name's link included, and
only once what a row will name is synced. A copy whose stats or hash don't hold is forgotten, and its
unit runs again where a build wants it. A disk tier that fills leaves the rest in the front tier, names
the filesystem, and fails nothing; a later owner tries again.

Under builds that run back to back the landing doesn't happen, so the front tier holds more for
longer. A restart in that stretch loses what hadn't landed, which costs those units a run.

## Snapshots

Snapshots are files in the disk tier. A run's session is written as a NAR under a temporary name,
hashed as it's written, then renamed to its stable name, and its row goes in before its snapshot
record, so a recorded snapshot always has its file. An owner publishing a batch writes each snapshot
side by side, then names the batch and records it in one transaction. A seed reads a snapshot straight
from there, with no daemon request.

Nothing on a publish's path syncs: each row is recorded unsynced, with the boot it was written in,
read from the kernel's `/proc/sys/kernel/random/boot_id` through `shikumi-state`'s `Boot`, and the
owner's upkeep syncs this boot's unsynced snapshots and their names a batch a step, then confirms them,
while no build runs. A row from a boot that's over stays unsynced: what that boot didn't write out, a
sync now can't bring back. Its next seed holds the copy to its row's hash, as every seed from the
cache does, confirms it where it holds and forgets it where it doesn't, so a restart costs a torn
snapshot's key one unseeded run and nothing else. Where the boot can't be read, nothing could tell its
boot was over, so a landing syncs its batch before recording it.

## Eviction

Eviction is the owner's last work, in the upkeep's lane. The owner plans it before the upkeep starts,
over what has landed in the disk tier: a copy still in the front tier is memory's, and neither counts
against the disk tier's bound nor goes.

The bound is read from the machine: the smaller of a tenth of its filesystem's size and half of what's
free there, counting the disk tier's own bytes as free. So the cache isn't what fills a disk, and the
bound doesn't fall as the cache grows.

Past it, the least recently used paths are chosen first, by the times in the state database. The
hand-over writes those for what a build made, and an edit's build for what it reused from the cache. A
no-op writes none: what it reuses is in its worktree's newest generation, which eviction never takes.
It never chooses one a registered worktree's kept generations, or the set a build named for its owner,
list as local, and the store is asked which of them it holds. A planning that fails costs the owner its
eviction and nothing else.

The lane then lets each go, one a step, only while none of the user's builds runs, and never one a live
lease names. Each step takes its path's lock and reads it again first. A row that changed, a use since
the plan, or a generation or named set that lists it now leaves it for a later owner to weigh. An
evicted path the store holds becomes the store's: its record stays and names the store. Any other is
forgotten with the action rows naming it.

Every build registers its worktree in the state database, beside its sandbox setup and its units,
since what the registration guards is the build's roots. The engine waits for it to land just before
it writes them, and a registration that fails fails the build with nothing rooted. A worktree whose
generations directory is gone leaves the registry at the next eviction's plan. What the kept
generations alone keep past the bound is said by name, and fails nothing.

## Publishing

The store is filled when something asks it for a store path, and only with what it asked for: a unit
built as a derivation, for its inputs, and a confirmation, for its derivation's input sources. Each is
published from its copy with what it refers to, every path after those it refers to, under a lease
while it's read. The push path uploads built outputs only, so it needs nothing asserted.

## The sweep

The owner removes what no row needs: what a writer that's gone left in `landing/`, a stable name no row
names, and each build's directory in the front tier that holds no copy a row names and that no
hand-over's lease holds.

Writers work outside the lane, another worktree's owner publishing a snapshot and a build making a
name or a lease among them. So the sweep passes over a writer's directory whose lock is held, and
judges a stable name only under its path's lock, taken without waiting, reading its row again there: a
name being put and recorded is under that lock. It lists the directories first, then reads the leases,
then the rows, so a directory a build is handing over is either leased still or named by its rows.

## Scale

- A build's reads of the cache are a row lookup per found path and a stat walk of its copy, on the
  data-parallel pool, so they grow with what the build reuses, all under one lease file.
- A hand-over is one rename per run directory and one commit, the earlier copies it keeps statted
  before that commit.
- A landing finds what to land through an index on the front tier's copies, so it grows with what's
  waiting rather than with the cache. It copies, hashes and syncs each byte once, a batch across the
  pool with one sync of the names and one commit.
- An eviction reads each row's path, size and copy once and sorts the candidates, linear in rows with
  a log factor.
