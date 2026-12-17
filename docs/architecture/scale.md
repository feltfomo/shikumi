# Scale

Shikumi is designed for repositories of 100k source files, a few thousand crates and many teams.
This page says what each path costs at that size and how the cost grows.

## Edit loop

O(affected units) `.drv` writes and builds, plus one batched validity query. The evaluator isn't in
it. Each unit the edit reaches costs an index lookup and, when its output can be reused, one more
round trip on the build's hold.

## No-op build

A no-op build costs:

- a stat per input of the plan cache's key, and a read and parse of its entry, which grows with the
  units;
- a stat of each file of every path package's source;
- one read of the action index per group of the walk;
- then the no-op guards: a stat per output, a few links and the newest generation's local list, with
  no connection to the daemon;
- or, when a guard fails, one batched validity query over the sources, what the walk found and the
  generations' manifests.

Synthesizing every unit's derivation for the lookup, and writing every node's file and path, grows
with each unit's direct dependencies, since a unit names only its direct libraries and their [reach
nodes](rust-backend.md#reach-nodes). So a no-op grows with the crates, not with crates times what
each reaches. It's spread across the data-parallel pool as each unit's inputs are found, and every
pass over all the units, taking what the walk found and holding it to the newest generation, runs
there too. Target 300 ms or less.

## Shell entry on a cache hit

A stat per keyed Nix file, rehashing only changed ones, and a read of the kept document. Target 0.2
s or less.

| Projects | Tracked `.nix` files | Producing the registry document on a hit, on 16 cores |
| --- | --- | --- |
| 3000 | 6002 | 89 ms |
| 10000 | 20002 | 281 ms |

It grows with the document, which a shell needs only part of.

## Closures

A build keeps each path's references once, so its table is linear in the paths and references its
units read. A unit's closure is the union of its inputs' kept closures, each made once and costing
four bytes a path, summed over the distinct paths units read.

The engine compares it in order with the closure its build slot's last run had, a comparison per
path, and hands the slot only the difference. The slot works that out and mounts and unmounts it
alone, so the slot's work and the kernel's serialized mount work follow what changed between a
slot's runs rather than a unit's reach. Clearing the slot's view reads each name in it, a lookup by
name each, in memory.

After a run its process looks up each entry the run bound, and the ones it kept only when it heard a
change to one. It holds an inotify watch for the view and each directory above it, a handful per
slot whatever the reach, against the user's `fs.inotify.max_user_watches`. Each slot holds one
instance against `fs.inotify.max_user_instances`.

## Views

A view holds an inode and a dentry per entry, its mountpoint, about a kilobyte of kernel memory
each. So a slot whose unit reaches 3,000 crates' outputs holds a few megabytes for them, and the
machine's full set of slots a few tens; what programs write there beside their outputs is bounded at
64 MiB a view.

Setting a view up is one tmpfs mount per slot process. Each run then costs a bind per entry added,
an unmount and a rename per entry removed, all in memory, and a bind and an unmount for its output,
under the kernel's mount lock as every bind is.

## Store

One path per unit stage, so millions of small paths over time. GC and SQLite registration at that
scale are measured before anything depends on them.

## Roots

A generation re-adds the manifests above the outputs that changed, about one per 4096 live paths
changed plus the tree's top, and one small manifest over the kept generations. A build whose set is
unchanged adds none and asks nothing beyond the build's one query.

Finding which changed hashes every manifest of the tree once, linear in the live set, across the
data-parallel pool and keeping only their addresses in memory. A hold is a temporary root per path,
so it's linear in what it holds. A worktree registers one root, so a collection walks its kept
generations' union once.

## State database

| Row | One per |
| --- | --- |
| provenance | output |
| action | unit's derivation |
| source-reads | run of a unit with a source-reads key |
| warm | recently hit output |
| sessions | worktree's sessions directory and session key, and session key alone |

Each is looked up or written by its indexed path, so a batch costs what it touches.

Source-reads rows are a few at most per key, but keys aren't bounded: a key names every input but
the source, so each change upstream gives every dependent a new one. Time bounds them instead. A row
stays only while a run records it or a build reuses it within the expiry, or until a build finds its
output gone, so the index holds the units of the commits built or reused in that window, a few sets
each.

A unit's build records itself in one write, and writes queued together share one commit, so the
fsyncs a build pays grow with how far its units' finishes are spread, not with their count.

Expiring the warm set costs what it removes. Refreshing its manifest reads the whole warm set and
the whole action index, holds their outputs in one batched check and deletes what's gone by primary
key. So it's linear in warm rows plus action rows, and runs in an eviction pass rather than on every
build.

## Lock

Linear in the number of artifacts, sharded so concurrent changes rarely conflict.
