# The memory root

The file work around a compiler, a run's directory, its session's bind and keep, a hand-over's moves,
lands on whatever filesystem those directories are on, and a compiler beside it shares that
filesystem's locks. So on Linux a build works in the user's memory root when it can:
`/dev/shm/shikumi-<uid>`, a directory of the user's own, closed to everyone else, on the memory
filesystem the kernel mounts there. It's the front tier of [Shikumi's cache](cache.md).

`shikumi-state`'s `memory` module owns where things go and the root's records. The engine's `upkeep`
module keeps the root within its bound and lands the front tier in the disk tier.

What it gives you: [the memory root](../capabilities/memory-root.md).

| What | In memory | On disk |
| --- | --- | --- |
| A worktree's sessions | a directory of its own under the root, the worktree's sessions path a link to it | at the sessions path itself |
| A build's run directories | the state directory's engine directory under the root | the state directory's `engine/` |
| Outputs a build hands the cache | the state directory's handed directory under the root | the state directory's `handed/` |

A run's output moves into the hand-over's directory by a rename, so the handed directory is on the
filesystem the run worked on. A session reaches its run by a bind at `/build/incremental`, so a run can
work on disk while its session stays in memory.

## What memory may hold

Memory goes with the machine's power, so only what's scratch or redone goes there.

- A run directory is scratch.
- An output in the front tier that's gone fails the stat its row is checked by, as any copy whose
  bytes aren't there does, and its unit runs again.
- A session that's gone is seeded from its snapshot, or from an empty start.
- A restart empties the root and leaves each worktree's link: the next build makes the directory
  again, empty.

## Placement

Every build of the user holds the user's build lock, `.building`, shared from its placement to its
return. It's in the memory root, at the path the user's uid fixes, and where there's no memory root
it's in [Shikumi's cache](cache.md), beside the upkeep's lock, so the owner's landing yields to builds
either way. Taking it is a wait of its own in the build's trace, for the `memory-upkeep` resource,
since only the upkeep below takes it whole, a chunk at a time.

The lock is taken in turns, so a build waits for the chunk in progress and never for the ones after
it, however soon the upkeep asks again. Why a bare lock can't promise that, and how a queue lock
beside it does, is in `shikumi-state`'s `turns` module. Its `lane` module beside it is the one shape for
work beside such a lock's sharers, which the upkeep, the ingest owner and the context cache's upkeep use. That's a chunk at a
time with the lock held whole, or, for work that may not run beside a sharer at all, a step at a time
with a look at the lock before each.

The build then reads what's free. The reserve is 2 GiB, free on the memory filesystem and in the
machine's `MemAvailable` both. The machine's memory reaches the root through one source, the
kernel's `/proc/meminfo` for a root `Root::find` finds, and a file of a test's own for one it plants.

A worktree's first build puts its sessions in memory if the reserve holds, and on disk otherwise. A
build that can't read the memory filesystem's room or the machine's memory works on disk, wherever
its sessions are, since nothing would hold the reserve. A run's placement reads the memory
filesystem's room, and the machine as [the machine's reserve](#the-machines-reserve) says.

A worktree in memory whose build starts under the reserve keeps its sessions there, within the bound
below, and the build works on disk from its first run. Its run directories, and so the outputs it
hands the cache, go to the state directory's directories on disk. While each placement still reads
a run's room above the reserve and its margin, a run reaches its session in memory through its bind.

Once a placement reads under the reserve and its margin, the build drains, as
[the machine's reserve](#the-machines-reserve) says, and each later run works on a copy of its
worktree's session, in a directory of its own on disk. A session in memory grows as its run writes
and would carry the machine under its reserve; a copy on disk grows there instead, and its unit still
reuses what the session saved, at the cost of the copy. The worktree's sessions in memory stay as they
were, the latest for the next build. The session a run leaves on disk goes to the worktree's owner,
which publishes it as a snapshot after the build, off its path, as
[an engine's directory](execution.md#an-engines-directory) says.

Each build writes when it started into its worktree's record in the root. The build's trace says where
its work was in its build line's `memory`: `used`, `filled`, `drained`, `unread`, `short`, `bound`
or `no-filesystem`, as the trace's schema defines them.

## The bound

The user's worktrees' sessions in memory together stay within a quarter of the memory filesystem's
size and an eighth of `MemTotal`, whichever is less, read from the machine each time, so nothing
configures it. A worktree's owner measures its sessions after each handover and writes the size into
its record.

Run directories and the front tier's outputs aren't in the bound. Placement reads the memory
filesystem's free space before each run, which counts what the front tier holds for every worktree of
the user, and the owner's landing empties the front tier. Each user has a bound of their own; several
users on one machine aren't capped together, and the reserve is what protects the machine.

## A filesystem that fills

Before each run's directory is made, the build reads the memory filesystem's free space. Below a run's
room, 256 MiB or half the filesystem's size, whichever is less, a run's directory goes to the engine's
directory on disk, which the engine claimed beside the memory one when it started.

A run in memory that fails runs again on disk, once, when its own error says
`No space left on device`, or the memory filesystem has less free than a run's room as it fails. That text is the C
library's in the C locale, which every program in the owned sandbox runs in: its environment names no
locale, and its view holds no locale data. A compile error the run would have hit anyway, caught by
the free-space reading, costs one run on disk that fails the same way, with its own diagnostics. The
failed run in memory leaves no record, and its directory goes with the build's, or at once in a build
the machine's reserve drained.

Either reading fills the build's memory: every run that starts after it goes to disk, and its
hand-over moves those outputs into the handed directory on disk. The next build decides afresh.
Sessions keep their place in memory: a run on disk works in its key's slot there all the same, through
its bind, and keeps its session there.

The unit's trace line says it ran again, and which reading said so, in `ran_out`. A fused pair whose
process failed that way releases nothing, and its metadata unit runs alone, on disk.

### A session that fills it

A session write fills the memory filesystem too, whether the build's runs are on disk from its start,
as a build under the reserve's are, or went there once it filled. A run whose session in its key's slot
fails by the same two readings, taken on the session's filesystem, runs again once with a session of
its own on disk, a copy of the one it took. That session goes once the run is done and leaves no
session to keep. Its unit's trace line says so in `session_ran_out`.

The failed run's session goes back to the worktree as any failed compile's does, minus the sessions
rustc left unfinished. rustc removes those only as a later compile finishes, so one left in a full
slot would keep the filesystem full until then. A session on disk that fails this way runs nothing
again, since a session of the run's own would be on the same filesystem.

## The machine's reserve

A memory filesystem's pages are memory the machine can only swap, and nothing bounds what a run writes
once it's placed: its output directory and its session are bound in from the root, outside the slot's
bounded view. So a build whose run directories or whose worktree's sessions are in memory keeps the
reserve by reading `MemAvailable` through its root's one source, the engine's `reserve` module owning
the readings.

- At each run's placement, the run goes to memory only if `MemAvailable` covers the reserve, a margin
  above it, and a run's charge, 32 MiB, for this run and for each run whose process is running in
  memory. The charge decides how many runs go to memory; a burst a large crate writes between two
  readings can come to many runs' charge, and the margin holds it, as
  [the reserve's charge](../bench/readings.md#the-reserves-charge) records. A
  run counts from its process taking a build slot to its exit, since a run waiting for a slot writes
  nothing. Otherwise, or when the machine can't be read, it goes to disk, and the build fills, as a
  full filesystem fills it. The placement takes that reading, and the memory filesystem's room, as
  file reads on the blocking pool, never on the runtime's thread.
- While any run's process is running in memory, the build reads again at each run's end and every
  100 ms between. A reading under the reserve and its margin, or one that fails, drains the build:
  no run starts in memory again, and it stops the newest run in memory, one a reading, until a
  reading is back over.
- A stopped run takes the ran-out path above: it runs again on disk, once, its unit's `ran_out` saying
  `memory`, and its directory in memory goes at once, which is what gives the memory back.
- Once drained, a run whose session is in memory works from its start on a copy of it in a directory
  of its own on disk, its unit's `session_ran_out` saying `memory`. A key with no session in the
  worktree seeds from the store's snapshot there, as a run in memory would.

The build line's `memory` says `drained`, or `unread` when a reading failed. The margin, a GiB, is set in the `reserve` module from a
guess at what the runs in memory write between two readings, not from a measurement. What the
readings can't promise is the rest of the machine: another program that takes memory faster than the
margin between two readings carries the machine under the reserve before a reading sees it.

## The upkeep

A worktree's ingest owner keeps the root as its last work, while it still holds `running.lock`, so a
wait for the owners waits for it too. One upkeep runs at a time, under the root's `.upkeep` lock; an
owner that finds it held leaves the work to that one.

It holds the user's build lock whole only for what a build could see half made: the sweep taking what
serves nothing out of use, a move's target made, and a move's land. Each is one short step, so a build
that starts meanwhile waits for one of those at most.

Each build holds the lock for its whole run, and the kernel gives a waiting whole lock no turn before
new shared ones, so builds that overlap leave no gap at all. The upkeep looks for one each time it
needs the lock, for `GAP`, in the engine's `upkeep` module, the patience it gives the lane's
`chunk_within`. Past that it says so and leaves the rest to a later owner, a move it began dropped.

Everything else, the measure's reads, a move's copy and the removal of every tree no build can reach,
holds no lock and runs only while none of the user's builds does, in any worktree. Before each step,
one file read, copied or removed, it looks at the build lock without waiting, as the `lane` module's
quiet steps do. The look, `Look::idle` in `shikumi-state`'s `turns` module, counts a build that holds
the lock or waits for it, and one that went on past the patience it asked with, as running. The
upkeep then stops, says where, and leaves the rest to a later owner. So a build never waits on that work, and the one step in
progress as it starts is the only one beside its compilers.

### Its steps, in order

1. **The sweep.** A directory under the root whose worktree's link is gone or leads elsewhere, or whose
   state directory is gone, is taken out of use and removed, with its record; so is a record of a
   worktree on disk that's gone. Then each ended engine's run directories go from the engine
   directories still in use.
2. **The measure.** The owner's worktree's sessions, wherever they are, by the bytes they take. A
   measure that stops leaves the size the last one wrote.
3. **The bound.** It counts the worktrees in memory and the owner's own, wherever that is, and moves
   what doesn't fit out to disk, or the owner's own in.
4. **The landing.** The outputs the front tier holds are copied to the cache's disk tier, a batch a
   step, as [Shikumi's cache](cache.md#landing) says, and each front-tier copy removed once it's
   recorded there. A disk tier that's full leaves the rest in the front tier and names the filesystem.
5. **The eviction.** The cache's least recently used outputs past its bound are let go, one a step, as
   [Shikumi's cache](cache.md#eviction) says.
6. **The cache's sweep.** What a landing that stopped left, a temporary copy or a stable name no row
   names, and each build's directory in the front tier that no row names and no hand-over holds.

### The sweep

With the sweep's directories goes what a move that stopped part way left: a copy in memory of a
worktree still on disk, taken out of use with the rest. Beside a worktree's sessions on disk it takes a
copy out of memory that didn't land, or the sessions a move in replaced, found outside the build lock,
since no build reaches them.

An engine directory in use can still hold a dead build's run directories. Each engine holds a lock
beside its own directory for its life, which the kernel drops however the process ends, and the
engine's work directory module is the one place that tells an ended engine by it. The sweep takes
each ended engine's directory a step at a time, its lock held so nothing claims the name, so a build
that died is cleaned up by whichever owner sweeps next, not only by a later build in its worktree.

No move is under way while the upkeep's lock is held, so none of these serves anything, and the sweep
is their one remover: the bound runs only after a sweep that finished. What a sweep took out and
didn't finish removing goes with the next. The sweep also runs alone, under the same locks, where
worktrees are deleted with no owner due after them: the benchmark harness runs it as each job's trees
go.

### The bound's moves

A worktree on disk claims no share until its own owner runs. The worktrees are kept most recently built
first, each while the sizes kept so far and its own fit. What's in memory past the bound on its own
goes out to disk, least recently built first, as after the bound shrank.

The owner's own worktree, on disk, claims its place by recency too. It moves in once it fits and the
reserve still holds with it in, on the memory filesystem and in `MemAvailable` both, since a memory
filesystem's pages are memory the machine can't reclaim. What would go out only to make it room goes
only if that move in would then pass the reserve's check, counting the room the evictions free:
nothing is evicted for a move in that won't land.

## A move

A move copies each slot to the other filesystem. Each source file is checked against the stats the
slot was kept with before it's copied, and its stat is taken again after. A stat holds the file's size,
times to the nanosecond, inode, device and mode, and any write moves its ctime. So a write before the
copy fails the first check and a write during it the second, while a write after it leaves a copy of
the version that was kept. The copy's own stat is taken once it's written.

Once the slot's last file is copied and none was added or lost, it records the stats of the copy,
since a stat names its file's inode and device, which a move between filesystems changes. A slot that
doesn't check out isn't copied, and costs its key a seed from its snapshot.

The copy takes the old one's place, under the build lock, only if no build of the worktree started
since the move began, which its record says; otherwise it's dropped, and the next owner tries again.
What's removed after, the sessions the copy replaced or the copy that didn't land, no build can reach.
The land swapped them out holding the build lock whole, so every build placed on them had returned,
and a build that places itself now finds the copy.

A move that stops for a build, or finds no gap to land in, leaves its copy for the next sweep. A move
in's copy left in memory holds no more than the move would have if it had landed. It started only once
the reserve held with the whole worktree in, so the memory filesystem and the machine keep the reserve
around it, and the next build's placement reads them as it reads any other. The bound doesn't count
it, and doesn't need to, since the next upkeep sweeps it before its bound runs, and no bound runs after
a sweep that didn't finish, so no second copy is made beside it.

## What it never touches

The root is found only if it's a directory the user owns, closed to everyone else, so nothing of
another user's is read or removed. A move lands only if no build of its worktree started, and a slot
lands only if every file of it read as it was kept, before and after its copy.

## With the one rule

[The rule](execution.md#one-rule) counts the file work a unit's start and its output's return need,
wherever it lands: making a run's directory in memory or on disk, binding its session, and handing its
output back. The memory root changes which filesystem that work is on, not what it is. Placement comes
before any unit starts, and the owner's keeps are made as the owner starts, beside whatever compiles.

The upkeep keeps every build of the user's, other worktrees' included, from waiting on it. Its steps
that hold the build lock are short and wait for a gap, and the rest, the landing's copies and the
eviction among them, stops at the first look that finds a build running. What overlaps a build's
compilers is the one step in progress as it started. That step finishes beside the build rather than
in its wait, since the filesystem can hold one write for as long as a commit takes.

## Where it runs

The memory filesystem at `/dev/shm`, its size and its limits are verified on NixOS only, where it's
mounted without `noexec`. The root reads the filesystem's mount flags, and where it forbids execution,
executables and proc macros' dylibs are placed by copy, as [execution](execution.md#executables) says.
A test with the flag planted and one that mounts a `noexec` tmpfs in a namespace hold that read.

Elsewhere, such as another distribution, a container whose `/dev/shm` is small, or macOS, which has
none, the root fails its check or the reserve, and builds work on disk. That's unverified: a run on
another distribution and in a container would verify it.
