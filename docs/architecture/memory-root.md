# The memory root

The file work around a compiler, a run's directory and a hand-over's moves, lands on whatever
filesystem those directories are on, and a compiler beside it shares that filesystem's locks. So on
Linux a build works in the user's memory root when it can: `/dev/shm/shikumi-<uid>/g2`, in a
directory of the user's own, closed to everyone else, on the memory filesystem the kernel mounts
there. It's the front tier of [Shikumi's cache](cache.md). A run's session isn't in it: every
session works and rests in its worktree's slot in Shikumi's cache on disk, as [Rust below the
crate](rust-incremental.md#lifecycle) says, bound into the run wherever its directory is.

`shikumi-state`'s `memory` module owns where things go and the root's records. The engine's `upkeep`
module keeps the root, and runs `shikumi-cache`'s landing of the front tier in the disk tier.

What it gives you: [the memory root](../capabilities/memory-root.md).

| What | In memory | On disk |
| --- | --- | --- |
| A build's run directories | the state directory's engine directory under the root | the state directory's `engine/` |
| Outputs a build hands the cache | the state directory's handed directory under the root | the state directory's `handed/` |
| What a build downloads | the root's `fetches/`, one for all of the user's worktrees | the state directory's `fetches/` |

A run's output moves into the hand-over's directory by a rename, so the handed directory is on the
filesystem the run worked on.

Every directory that serves one state directory has a record beside it under the root, naming that
state directory. The record's format is `shikumi-memory 3`; a record of another format is no record,
and its directory goes with the next sweep. `fetches/` serves no single state directory, so it has
no record, and [its claims](#downloads) say what in it is still wanted.

## What memory may hold

Memory goes with the machine's power, so only what's scratch or redone goes there.

- A run directory is scratch.
- A download can be fetched again.
- An output in the front tier that's gone fails the stat its row is checked by, as any copy whose
  bytes aren't there does, and its unit runs again.
- A restart empties the root, and the next build makes again what it works in.

## Downloads

A build in the owned sandbox downloads each fetched input itself, and the user's builds share what
they download. The engine's `homing` module runs the downloads, and `shikumi-cache`'s `downloads`
module owns the directory they share.

Each path has a **claim** beside its tree, a file whose lock says who holds it and whose text says
how many bytes it takes.

- **Downloading.** A build takes the path's claim whole, downloads into a directory beside it,
  checks the bytes against the hash the fetch declares, and renames them into place. Another build
  that wants the path waits on the claim, then reads the same tree, or downloads it itself if the
  first build died. A tree that's there already is checked against the same hash first, since a
  power cut can leave one on disk whose bytes never reached it.
- **Held.** Each build that reads the tree shares its claim until the hand-over's commit has a row
  naming the tree. From then on the row keeps it, until an owner lands it in the cache's disk tier.
- **Bounded.** The claims' bytes together stay within the bound `Root::fetches` gives. A fetch
  declares no size, so its claim takes a fixed share, `SHARE`, and its program can't write a file
  past that. Once the tree is whole the claim takes its real size. A fetch that gives a directory
  could pass its share one file at a time, so it never goes to memory.
- **Counted.** The count is made under one lock, and costs what's running, never what's whole. A
  claim lists only the downloads that run. One nobody holds is a dead build's and counts nothing, so
  a killed build leaks no room.

The whole trees' bytes are one record beside the claims: the bytes of all of them but one, and that
one's name and size, which count while it's there. It's written just before that tree is renamed in
or out, so a crash on either side of the rename leaves the count right. A lost record is made again
from the claims.

A landing gives a download's room back, with its claim held. A tree a build still holds stays, and
counts, until a later upkeep.

- One it copied goes as the sweep's do. Once its row says it landed, a rename sets it aside, and
  it's removed.
- One it moves goes by the landing's own rename. That's under the directory's lock, taken inside
  [the leases' lock](cache.md#leases). Nothing takes the two the other way round.

A download that has no room waits until none of the build's compilers runs, and so does every
download of a build that works on disk. The build then downloads it to `fetches/` in the state
directory, and says once how many waited. It never waits for an owner.

The cache's sweep removes a tree and its claim once no build holds the claim and no row names the
tree, which costs one row's read for each claim. It looks for a build before it judges each one. It
sets a tree aside under the lock and removes it with the lock free, so a build that claims meanwhile
waits for a rename and not for a removal.

## Placement

Every build of the user holds the user's build lock, shared from its placement to its return. It's
among [the shared locks](contracts.md#the-shared-locks), memory root or not, beside the upkeep's, so
the owner's landing yields to builds either way. Taking it is a wait of its own in the build's
trace, for the `memory-upkeep` resource, since only the upkeep below takes it whole, a chunk at a
time.

The lock is taken in turns, so a build waits for the chunk in progress and never for the ones after
it, however soon the upkeep asks again. Why a bare lock can't promise that, and how a queue lock
beside it does, is in `shikumi-state`'s `turns` module. Its `lane` module beside it is the one shape
for work beside such a lock's sharers, which the upkeep and the context cache's upkeep use. That's a
chunk at a time with the lock held whole, or, for work that may not run beside a sharer at all, a
step at a time with a look at the lock before each.

The build then reads what's free. The reserve is 2 GiB, free on the memory filesystem and in the
machine's `MemAvailable` both. The machine's memory reaches the root through one source, the
kernel's `/proc/meminfo` for a root `Root::find` finds, and a file of a test's own for one it
plants.

A build works in memory if the reserve holds as it starts, and on disk otherwise. A build that can't
read the memory filesystem's room or the machine's memory works on disk, since nothing would hold
the reserve. A run's placement reads the memory filesystem's room, and the machine as [the machine's
reserve](#the-machines-reserve) says.

The build's trace says where its work was in its build line's `memory`: `used`, `filled`, `drained`,
`unread`, `short` or `no-filesystem`, as the trace's schema defines them.

## A filesystem that fills

Before each run's directory is made, the build reads the memory filesystem's free space. Below a
run's room, the engine's `RUN_ROOM` or half the filesystem's size, whichever is less, a run's
directory goes to the engine's directory on disk, which the engine claimed beside the memory one
when it started.

A run in memory that fails for want of room runs again on disk, once. Two readings say it failed
that way: its own error says `No space left on device`, or the memory filesystem has less free than
a run's room as it fails. That text is the C library's in the C locale, which every program in the
owned sandbox runs in: its environment names no locale, and its view holds no locale data. A compile
error the run would have hit anyway, caught by the free-space reading, costs one run on disk that
fails the same way, with its own diagnostics.

What the run again does turns on whether the failed run's tool finished, as its program's tool line
says. When it did, and only the program's own work after it failed, such as placing what the tool
made into its output, the run again places that work and runs no tool. It gets the warm directory
the failed run had, neither given back nor seeded again in between, and the variable the plan's warm
description names for placing, set for that run alone. Nothing a run finds in a warm directory is
placed on its own say.

When the tool didn't finish, the run again runs it again from the start the failed run had. The
failed run's session goes back to the worktree as any failed compile's does, minus the sessions
rustc left unfinished, which rustc removes only when a later compile loads a session or finishes its
own. The run again seeds from it, and a run with no session starts empty both times. A run with no
session whose tool finished runs it again the same way: its work was in its output, in memory, so
nothing on disk holds it to place, and both runs start empty, so they give the same outputs.

A fused pair releases once: its metadata unit takes the first release either run makes, and a run
again after a run that released hands nothing over. A run that released and then failed before its
tool finished leaves a pair built by two runs of its tool, which isn't recorded as one compile, so
it runs as one at its next build.

Either reading fills the build's memory: every run that starts after it goes to disk, and its
hand-over moves those outputs into the handed directory on disk. The next build decides afresh. The
unit's trace line says it ran again, and which reading said so, in `ran_out`, and what its run again
did, placed or ran, in `again`.

## The machine's reserve

A memory filesystem's pages are memory the machine can only swap, and nothing bounds what a run
writes once it's placed: its output directory is bound in from the root, outside the slot's bounded
view. So a build whose run directories are in memory keeps the reserve by reading `MemAvailable`
through its root's one source, the engine's `reserve` module owning the readings.

- At each run's placement, the run goes to memory only if `MemAvailable` covers the reserve, a
  margin above it, and a run's charge, `RUN_CHARGE`, for this run and for each run whose process is
  running in memory. The charge decides how many runs go to memory; a burst a large crate writes
  between two readings can come to many runs' charge, and the margin holds it, as [the reserve's
  charge](../bench/readings.md#the-reserves-charge) records. A run counts from its process taking a
  build slot to its exit, since a run waiting for a slot writes nothing. Otherwise, or when the
  machine can't be read, it goes to disk, and the build fills, as a full filesystem fills it. The
  placement takes that reading, and the memory filesystem's room, as file reads on the blocking
  pool, never on a runtime worker.
- While any run's process is running in memory, the build reads again at each run's end and every
  100 ms between. A reading under the reserve and its margin, or one that fails, drains the build:
  no run starts in memory again, and it stops the newest run in memory, one a reading, until a
  reading is back over.
- A stopped run takes the ran-out path above: it runs again on disk, once, its unit's `ran_out`
  saying `memory`, and its directory in memory goes at once, which is what gives the memory back.

The build line's `memory` says `drained`, or `unread` when a reading failed. The margin, a GiB, is
set in the `reserve` module from a guess at what the runs in memory write between two readings, not
from a measurement. What the readings can't promise is the rest of the machine: another program that
takes memory faster than the margin between two readings carries the machine under the reserve
before a reading sees it.

## The upkeep

A worktree's ingest owner keeps the root as its last work, while it still holds `running.lock`, so a
wait for the owners waits for it too. One upkeep runs at a time, under the user's upkeep lock; an
owner that finds it held leaves the work to that one. Each of its parts is a span of the owner's
trace.

It holds the user's build lock whole only for what a build could see half made: the sweep taking
what serves nothing out of use. That's one short step, so a build that starts meanwhile waits for it
at most.

Each build holds the lock for its whole run, and the kernel gives a waiting whole lock no turn
before new shared ones, so builds that overlap leave no gap at all. The upkeep looks for one each
time it needs the lock, for `GAP`, in the engine's `upkeep` module, the patience it gives the lane's
`chunk_within`. Past that it says so and leaves the rest to a later owner.

Everything else, the landing's copies and the removal of every tree no build can reach, holds no
build lock and runs only while none of the user's builds does, in any worktree. Before each step,
one tree removed or one batch landed, it looks at the build lock without waiting, as the `lane`
module's quiet steps do. The look, `Look::idle` in `shikumi-state`'s `turns` module, counts a build
that holds the lock or waits for it, and one that went on past the patience it asked with, as
running. The upkeep then stops, says where, and leaves the rest to a later owner. So a build never
waits on that work, and the one step in progress as it starts is the only one beside its compilers.

### Its steps, in order

1. **The sweep**, a `memory-sweep` span. A directory under the root whose state directory on disk is
   gone, or whose record is of another format, is taken out of use and removed, with its record.
   Then each ended engine's run directories go from the engine directories still in use.
2. **The landing**, a `landing` span. What the front tier holds is copied to the cache's disk
   tier, a batch a step, as [Shikumi's cache](cache.md#landing) says, and each front-tier copy
   removed once it's recorded there. One already on that filesystem, as a build that worked on disk
   leaves it, is moved instead. A disk tier that's full leaves the rest in the front tier and names
   the filesystem.
3. **The cache's sweep**, a `cache-sweep` span. What a landing that stopped left, a temporary copy
   or a stable name no row names, each build's directory in the front tier that no row names and no
   hand-over holds, and each [download](#downloads) that no row names and no build holds.
4. **The eviction**, an `eviction` span. The cache's least recently used outputs past its bound are
   let go, one a step, as [Shikumi's cache](cache.md#eviction) says.

### The sweep

An engine directory in use can still hold a dead build's run directories. Each engine holds a lock
beside its own directory for its life, which the kernel drops however the process ends, and the
engine's work directory module is the one place that tells an ended engine by it. The sweep takes
each ended engine's directory a step at a time, its lock held so nothing claims the name, so a build
that died is cleaned up by whichever owner sweeps next, not only by a later build in its worktree.

What a sweep took out and didn't finish removing goes with the next. The sweep also runs alone,
under the same locks, where state directories are deleted with no owner due after them: the
benchmark harness runs it as each job's trees go.

## What it never touches

The root is found only if it's a directory the user owns, closed to everyone else, so nothing of
another user's is read or removed.

## With the one rule

[The rule](execution.md#one-rule) counts the file work a unit's start and its output's return need,
wherever it lands: making a run's directory in memory or on disk, binding its key's slot, and
handing its output back. The memory root changes which filesystem that work is on, not what it is.
Placement comes before any unit starts, and the owner's keeps are made as the owner starts, beside
whatever compiles.

The upkeep keeps every build of the user's, other worktrees' included, from waiting on it. Its step
that holds the build lock is short and waits for a gap, and the rest, the landing's copies and the
eviction among them, stops at the first look that finds a build running. What overlaps a build's
compilers is the one step in progress as it started. That step finishes beside the build rather than
in its wait, since the filesystem can hold one write for as long as a commit takes.

## Where it runs

The memory filesystem at `/dev/shm`, its size and its limits are verified on NixOS only, where it's
mounted without `noexec`. The root reads the filesystem's mount flags, and where it forbids
execution, executables and proc macros' dylibs are placed by copy, as
[execution](execution.md#executables) says. A test with the flag planted and one that mounts a
`noexec` tmpfs in a namespace hold that read.

Elsewhere, such as another distribution or a container whose `/dev/shm` is small, the root fails
its check or the reserve, and builds work on disk. That's unverified: a run on
another distribution and in a container would verify it.
