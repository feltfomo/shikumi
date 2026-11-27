# Descriptor table

How many descriptors `shikumi build` holds open at once, on the benchmark's generated Rust workspace
at three sizes, cold, on one 16-core Linux machine. The descriptor table's size in
[the descriptors crate](../../crates/descriptors/src/lib.rs) rests on these counts.

| Crates | Slots | Peak open | Table size reached |
| ------ | ----- | --------- | ------------------ |
| 36     | 4     | 169       | 256                |
| 36     | 16    | 225       | 256                |
| 240    | 8     | 629, 635  | 1024               |
| 240    | 16    | 765, 770  | 1024               |
| 3000   | 16    | 6287      | 8192               |

## What was measured

Each row is one cold `shikumi build --tests` of `shikumi-bench generate rust-workspace` with seed
970101, depth 12, four dependencies a crate, six modules a crate, 24 functions a module, 25 percent
generic, 48 large modules of 40 functions and eight large dependencies, at the crate count given.
Every build had a fresh state directory and a store without its outputs. A sampler read
`/proc/<pid>/fd` and the `FDSize` line of `/proc/<pid>/status` every millisecond until the build
exited, and kept the largest of each. The two 240-crate counts are two runs.

The 36- and 240-crate builds ran with a soft limit of 1024 open descriptors, and the 3000-crate
build in the table with the soft limit raised to its hard limit, 524288, by the shell that started
it. These counts were taken before `shikumi build` raised its own limit.

## The soft limit

The same 3000-crate build at 16 slots, cold, under a soft limit of 1024 and a hard limit of
524288, and then under a hard limit of 1024:

| Build                                      | Limits, soft and hard | Outcome                              | Peak open | Table size reached |
| ------------------------------------------ | --------------------- | ------------------------------------ | --------- | ------------------ |
| Before the build raised its own limit      | 1024, 524288          | failed, too many open files          | 1021      | 1024               |
| Raising its soft limit to the hard one     | 1024, 524288          | built                                | 5699      | 65536              |
| Raising it, with nothing to raise it to    | 1024, 1024            | failed, saying its limit and how to raise it | 1022 | 1024           |

The build that raised its limit grew its table to 65536 as it started, so its table didn't grow
while it ran.

## What it shows

What a build holds open grows with its workspace's crates and with its slots together: about 4.7 a
slot at 36 crates and 17 a slot at 240, and about 2.7 a crate at 16 slots. No fixed part and
per-slot part fit both sizes, so the table is sized as one bound instead. The table holds 65536,
which is ten times the 3000-crate build's peak at 16 slots. Its array of file pointers is 512 KiB
and its three bitmaps 16 KiB more, kernel memory the process holds until it exits.

## Starting a program

A build that raised its soft limit gives each program it starts the limit the build started
with, through a hook between fork and exec, so std forks the build to start it. A fork copies the
build's page tables on the runtime thread, which grows with the build's size; posix_spawn, which
std uses for a command with no hook, doesn't. The worktree's owner and its remover set their own
limit and are given none back, but the owner keeps a hook of its own, so it still forks.

Every start of the 3000-crate cold build, under `strace -T` on its runtime thread, with the
owner's keeps on its command line, where its exec failed, and in a file, where it ran:

| Program               | Keeps on the command line | Keeps in a file |
| --------------------- | ------------------------- | --------------- |
| `rustc -vV`           | 0.59 ms                   | 0.66 ms         |
| `rustc --print cfg`   | 0.27 ms                   | 0.33 ms         |
| `cargo metadata`      | 0.35 ms                   | 0.34 ms         |
| `cargo --unit-graph`  | 0.30 ms                   | 0.34 ms         |
| `git ls-files`        | 1.1 ms                    | 1.0 ms          |
| the worktree's owner  | 7.6 ms                    | 5.3 ms          |

The no-op build after each starts `git ls-files` alone, in 0.60 ms both times, and no remover,
since nothing was set aside.

strace's own stops can lengthen a traced call, so the two longest were timed again untraced. A
sampler read the build's resident set, mappings and threads from `/proc` every 2 ms, and the first
time it saw `git` or the owner among the build's children, it started a separate process the
build's size at that moment, which timed 100 starts each way. Nothing traced the build.

| Start                 | Build's size as it started        | fork then exec, median and p90 | posix_spawn, median |
| --------------------- | --------------------------------- | ------------------------------ | ------------------- |
| `git ls-files`        | 79 MB resident, 107 maps, 19 threads | 1.2 ms, 2.2 ms              | 0.11 ms             |
| the worktree's owner  | 566 MB resident, 269 maps, 93 threads | 11.0 ms, 15.7 ms           | 0.12 ms             |

The `git` row is the second, no-op build's, since the sampler missed the cold build's shorter run
of it. So `git ls-files` costs the runtime thread about a millisecond, and the owner's fork about
ten, where a spawn would cost a tenth of a millisecond either way.

## Handing the owner its keeps

A build hands its owner a keep for each run it kept a session for, and each keep names two paths.
The 3000-crate cold build hands 6002. Written on the owner's command line, they outgrew `ARG_MAX`,
2 MiB under an 8 MiB stack limit: the owner's exec failed with E2BIG, and the build did the owner's
work itself, 64 s of adds before it returned. In an in-memory file the owner inherits, the same
build hands all 6002, returns with 1143 paths on their way to the store, and its owner adds them
and exits 0.
