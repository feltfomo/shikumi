# Contracts

Every machine contract is JSON with a published schema, and changes only through a reviewed design
change, by a version bump its schema records. A version is fixed once it's published, by reaching
the main branch or a release: from then on, a change that makes its validator refuse a document it
accepted before bumps the version. Before that, while the branch that introduced it is the only
place it's read, the version may still change as that work settles. The build trace is the
contract a build's every reader shares, so its lines are described here.

| Contract | Format | Owner | Readers | Status |
| --- | --- | --- | --- | --- |
| Registry document `shikumi.registry` | JSON with a schema, `registry.schema.json` version 1.0 | `shikumi-registry`'s checker produces it from the serialized declarations | every step and service, repository tools, the viewer | Current |
| Serialized declarations `shikumi.declarations` | JSON with a schema, `declarations.schema.json` version 1.0 | declaration layer | the checker | Current |
| Evaluation answer `shikumi.evaluation` | JSON with a schema, `evaluation.schema.json` version 1.0 | the declaration layer's `produce.nix`, for each evaluation | the producer, which assembles the serialized declarations from the answers | Current |
| Lock `shikumi.lock` | JSON lines, one artifact per line, sorted and sharded, with `lock.schema.json` for `lock.json` and `lock-entry.schema.json` for a line, version 1.0 | `shikumi-lock` | the producer, reviewers, grep | Current |
| Toolchain context `shikumi.toolchain-context` | JSON with a schema, `toolchain-context.schema.json` version 1.0, unpublished | `shikumi-registry`'s producer, from the catalog | backends and shells, once they exist | Current |
| Build trace | JSON lines with a schema, `trace.schema.json` version 15.11, which reads 15.0 to 15.11, each minor additive | core | benchmarks, profiling tools | Current |
| Additions journal | JSON lines with a schema, `journal.schema.json` version 1.0, beside a build's trace with `.added` after its name, appended as each store path is added and removed once the trace is written | core | `shikumi-bench journal`, which lists the store paths a build ended before it wrote its trace added | Current |
| A build's own word `shikumi.witness` | one line of JSON with a schema, `witness.schema.json` version 1.0, the first line of every derivation's log | `shikumi-witness`, which every derivation starts with | the engine, which reads what vouches for a build's output from it | Current |
| Cache manifest | JSON with a schema | core | core on other machines | Accepted target |
| Benchmark record | JSON lines with a schema, `record.schema.json` version 18.8, which reads 14.0 | benchmark harness | benchmark comparisons, the execution measurement, every backend's speed claims | Current |
| Operation counts | JSON lines with a schema, `counts.schema.json` version 1.3, which reads 1.0 | benchmark harness | the bar's verdict, every report of a build's filesystem, mount and connection work | Current |
| Cargo critical path | JSON lines with a schema, `cargo-path.schema.json` version 6.1, which reads 6.0 | benchmark harness | every report setting Shikumi's critical path beside Cargo's | Current |
| Overhead fixture graph | JSON with a schema, `overhead-units.schema.json` version 4.1, which reads 4.0 and writes its version as `{"major", "minor"}` like every other contract | benchmark harness | the execution measurement | Current |
| Cores record | JSON lines with a schema, `cores.schema.json` version 2.10, which reads 2.0 | benchmark harness | every breakdown of a gate's, a job's or a reading's CPU by step, and of its storage I/O by process | Current |
| Session manifest | JSON lines with a schema, `session-manifest.schema.json` version 1.0 | benchmark harness | `bar session-changes` | Current |
| Conformance report `shikumi.conformance.report` | JSON with a schema, `report.schema.json` version 1.0 | conformance harness | the gate's conformance VMs, the platform matrix's guest | Current |
| Machine result `shikumi.platforms.result` | JSON with a schema, `result.schema.json` version 1.0 | platform matrix | `shikumi-platform run`, which judges each machine from it | Current |

Sixteen contracts are current:

- the six benchmark contracts, with their schemas in `bench/schema/`;
- the build trace and the additions journal, owned by `shikumi-trace` with their schemas in
  `crates/trace/schema/`;
- a build's own word, read in `shikumi-action` with its schema in `crates/action/schema/`;
- the registry document, the serialized declarations, each evaluation's answer and the toolchain
  context, with their schemas in `crates/registry/schema/`;
- the lock, with its schemas in `crates/lock/schema/`;
- the conformance report, with its schema in `crates/conformance/schema/`;
- the machine result, with its schema in `crates/platforms/schema/`.

## The build trace

A trace is a header line, then a line per run of a step, then a line per unit, then wait lines, then
lock lines, then wake lines, and it ends with a build line. Every time is on the monotonic clock
from the trace's start.

### The header

The header holds when the trace started on the Unix clock and on the machine's monotonic clock,
which puts the spans on the clock of whatever process timed the build.

### Spans and their releases

Each run of a step says what released it:

- the command's start;
- the step whose data it needed;
- a time part way through another unit's step, as a fused pair releases its metadata unit;
- a resource it queued for, and when it asked and got it.

A queue behind one of the build's own steps also names that step and when it held the resource,
`held-by`, as a write queued for the state database's write lock names the write that held it. So a
reading says whose hold the queue waited on, and the critical path counts the wait as that step's
work. A step it names was written before it and ended by its start, which reading a trace checks.

A run that stopped before its program's exit was read, as a failed build stops the units still
running, still has its step's span. The span runs from just before its program started to the moment
it stopped, and says it stopped. So a release part way through a pair's process that was then
stopped has a span to name, and a failed build's trace reads like any other.

A span timed on one of the build's runtime workers also gives that worker's time on a CPU and its
run delay, the time it sat runnable waiting for a CPU, read from its schedstat beside the span's
start and end, with the worker's thread id. A span that starts on one worker and ends on another
gives none. A queue asked for or granted on a worker gives the same counters beside its ask and its
grant. A span, ask or grant read on another thread or in another process gives none.

A span still names the thread its start was read on, a worker or any other, so a capture of that
thread's switches can read it. A trace from before the build had workers names no thread, and its
readings are all one runtime thread's.

### Unit lines

A line per unit says which executor ran it, and whether as one process with its pair, or that it was
reused. Where its program said, it gives when the tool it runs started and exited: the Rust builder
stamps rustc's start and exit on the clock the trace reads and prints them in a line the backend
names, which the engine keeps out of what the program printed.

The same line holds each part of the unit's setup and of its program's work around its tool, and
each bounded resource the unit held, with when it was granted and given back, and the height its
build's queue ordered its claims by, so a reading can tell which of the units waiting on a resource
was the most urgent. Its unmounts part also says how many of its slot's last entries it took down
and the CPU its slot's process spent on them. Beside the part's wall time, that tells work from
waiting, on the kernel's mount lock among others.

A unit that ran and whose derivation is marked as giving different bytes from one build to the next
says so on its line, with how that was found: a rebuild of it met an earlier build's other bytes, or
the push's check built it twice and got other bytes. That's why it got no cutoff or cache hit though
nothing it reads changed.

### Wait lines

A wait line is written for each stretch something on Shikumi's side waited, in the order the waits
ended. It says what was waited on, where in the code the wait came from, what it waited for where
that has a name, and when it was asked for, began and ended. Only a job begins after its ask, when
a pool thread takes it up.

The kinds of wait, each with what it's written for, are `WaitKind` in [the trace
crate](../../crates/trace/src/lib.rs), and [the trace's
schema](../../crates/trace/schema/trace.schema.json) lists their names. Each kind has one recorder.
A job's line is recorded by the wake that hands its result over, on the job's thread, and a sleep's
by that wake or by the watched poll it ended in. A lock take's comes from the hook its taker gives
the lock's one taking function, and a database retry's from the observer the build opens the
database with.

A watched task's own poll records its busy polls, each with how long its own work ran on its CPU as
its thread's readings bound it, so no time it spent off its CPU reads as its work. The runtime's
poll hooks record a held poll of any task on the build's runtime, with the worker's thread, the wait
for a CPU as the worker's readings bound it, and, where the kernel counts them, the thread's page
faults and switches. A job awaited by a task nothing watches is recorded by no one.

A held poll still under way as its trace ends is recorded by the trace's end, up to there. So a held
line that ends where its trace does may have gone on, and it has no faults or switches, which the
kernel gives only to the thread itself. Such a line also says the most its worker may have been
waiting for a CPU at that moment, `unfinished_wait_ns`, since the kernel counts a wait only once
it's over. A poll that this could bring under the late bound fails no build, and
[scheduling](scheduling.md#no-wait-without-a-reason) has the rule.

Every watched task gets a number in its trace, and each wait line and span names the task it was
made for: a job's line the task that started it, a busy poll's the task polled, and a sleep, a lock
take, a retry or a span the task being polled, or whose job was running, as it was recorded. So a
reader can tell a step's own waits from the waits of the tasks running beside it. A line nothing
watched made names none.

### Lock lines

A lock line is written for each lock file the process held, through a take whose hook its trace
gave, in the order taken. It names the lock's path, the code that asked for the hook, the task, and
the step of the shortest span of that task covering the take, or of a span outside every task for a
take outside every task, as an owner's are. It runs from when the take held the lock to when the
lock went: the lock is its open file's, so the release is read just after that file closes. A lock
the process still held as its trace finished, as an owner holds the ingest lock past its trace, has
no release. A lock wait in one process's trace and a hold of the same path in another's put side by
side on the monotonic clock say who held the lock over the wait.

### Seeds

What a run's session was seeded from is one of `Seed`'s names, in the trace crate beside the wait
kinds, which the build's hand-over to its owner names too. Each keep is a span of its unit's,
and an owner's trace carries a span for each part of its upkeep: `memory-sweep`, `landing`,
`cache-sweep` and `eviction`.

### Wake lines

A wake line is written for each time one of the build's runtime workers parked and came back, and
for each input the gatherer took, saying which arm of its wait took it. The runtime's park and
unpark hooks record each worker's, with its counters and thread id, and whether it blocked. Linux
counts the worker's voluntary switches: one counted since the park means it waited, while none means
the runtime's driver had an event ready at once. A kernel that keeps no such count leaves it
unmeasured.

Each unpark also says what woke a worker. The build's root future and each task the engine's
scheduler spawns are wrapped so their wakers mark, as they fire, where the wake came from: another
thread, the blocking pool, the data-parallel pool, or Tokio's driver on a parked worker. The driver
covers I/O, signals and timers without saying which, since Tokio's stable API doesn't.

The mark is the build's, not a worker's, since Tokio picks which worker a wake unparks: the first
mark since any worker last came back is the one the next unpark writes, and a mark from a job of
either pool also names the file and line of the call that started the job. With none, the unpark
hook names a task no wrapper watches that another thread woke, which waits in the runtime's global
queue, or calls the wake unseen. A worker that polls the driver without parking, as Tokio's
maintenance does, runs no hooks: that poll is no park and writes no line, and a watched wake it
fires marks nothing. So a reading puts each wait of the workers on what ended it, with no profiler
beside the build.

### The build line

A build ends its trace with a line saying the source and output bytes it sent. When it keeps
incremental sessions, the line says how many work products those took from the sessions they were
seeded with, since a session is kept after its unit's line.

The line names every store path it added: the engine records each where it adds it or has it built,
and the paths its roots' links gained, so a measurement can delete what each of its jobs made. It
names the outputs it handed Shikumi's cache, the ones earlier builds handed over that it used while
they still waited to be landed, and how it placed its executables, and an owner's names
what it copied to the cache's disk tier. A build that fails still writes its trace, ending in a
failed line that names what it added before it stopped. A trace whose steps break its rules is
written as its header and that failed line alone, since what the build added is in the store
whatever its steps say, and the rule it broke fails the build.

A build run on a runtime also says how many threads that runtime's blocking pool had made as its
units began and as they ended. The pool keeps every thread it makes, so the growth between them is
the jobs that found no thread idle and made one, which Tokio does while holding the lock every job's
start takes. It also says how many threads the process started outside its pools over those units,
and how many were running as they began and ended, so a thread that outlives its owner shows.

Its steps are the same closed set a benchmark record's buckets name, so a measurement and a trace of
the same build agree.

## The state database

The state database isn't a contract: no other program reads it. It's the core's internal state, with
a versioned schema that [every binary of its
generation](roots-and-state.md#generations-of-shikumi) shares.

## The shared locks

Every generation of Shikumi shares one directory of locks, `$XDG_STATE_HOME/shikumi/locks/`, the
same with a memory root and without. Its layout is a contract between versions: no later one may
change a file's name or how it's taken, since a removal by any of them has to see every build
compiling. `Name` in `shikumi-state`'s `locks` module is the definition.

| File | Whose | Who takes it |
| --- | --- | --- |
| `compile.gate` | every generation's | a build, shared, let go at once, before it asks for the queue |
| `compile.queue` | every generation's | a build, shared, while it asks for the lock |
| `compile` | every generation's | a build, shared, from before its first unit to after its last |
| `build-g2.queue` | this generation's | a build, shared, while it asks for the build lock |
| `build-g2` | this generation's | a build, shared, from its placement to its return; an owner, whole, for a step a build could see half made |
| `upkeep-g2` | this generation's | an owner, whole, for all of its upkeep |

A build takes the first three at its compile window, in that order. It holds only `compile` while
its units run.
