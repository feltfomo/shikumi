# The owners' side of a job

Three readings name what the worktree's ingest owners, and every other Shikumi process of a round,
did around a bar's timed builds, from the traces the job keeps beside each build's own.

## What a build's owners did

`shikumi-bench bar owner-work` reads the traces of the owners each timed Shikumi build started or
waited for. For each build it prints the sessions they kept, a span per keep, each keep's walk,
hash, record and writeback, and each part of their upkeep, the memory root's sweep, the landing, the
cache's sweep and the eviction, each as its spans' count and their summed seconds. An owner keeps
its sessions beside each other, so a keep part's sum is the work across every core, not its wall,
and a keep's record span is the transaction it shares with the keeps written beside it.

## A keep a build waited on

`shikumi-bench bar seed-waits --records … --traces …` sets each timed Shikumi build's `seed-wait`
beside the keep of the same unit that the owners of its lead builds made, the untimed builds before
it. The keep is put on the timed build's clock from both traces' headers. For each wait it prints
how long it was, how long the keep ran and where it ended against the wait, and the keep's walk,
hash, record and writeback, with the rest of its span a remainder. A wait whose unit no lead's owner
kept says so.

The keep's stretch from its hash's end to its record's start is split by what its owner's writer did
meanwhile, each instant to the first that covers it: other keeps' whole writes, each named, with the
longest of their steps there and how much of it fell inside; the owner's lock and database waits;
and an earlier transaction's writebacks, from its record's end to the end of the last of its keeps'
writebacks, which the writer finishes before it takes the next transaction. What none covers is the
remainder. The keep's record is its whole write, from its queue's start to its WAL sync's end. Where
the trace splits it, the write is split into the committer's queue, the transaction's wait for
SQLite's write lock, its group's other writes, its rows, SQLite's commit and the WAL's sync, with
what none covers a remainder. The keep's record's transaction is listed by the other keeps it wrote,
beside the machine's stall over it when the job's cores record is given.

## What ran beside a long step

`shikumi-bench bar beside --records … --traces … --over-ms <n> [--cores …]` takes each step a timed
Shikumi build's critical path stays on for at least `n` ms. Beside each it prints every span of the
round's other traces that overlaps it, by process and step, and the time none covers as a remainder.
The other traces are the timed build's owner, its leads and their owners, each named from its file's
name. Every time goes on the monotonic clock by its trace's header.

Each of the build's lock waits in the step, of 0.1 ms or more, is put on the holds of the same lock
that cover it in any trace of the round. Each holder comes with its process, the step it took the
lock under, the code that took it, and how much of the wait it covers. A wait no hold covers prints
"no holder in the round's traces", or, where a trace of the round is from before traces wrote their
holds, that its holder isn't recorded there. With the job's cores record, the machine's stall on
storage I/O over the step is printed too. Last comes every checkpoint in the rounds' traces, with
its pages and the timed builds it ran beside.
