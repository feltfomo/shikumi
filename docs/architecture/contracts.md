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
| Build trace | JSON lines with a schema, `trace.schema.json` version 13.9, which reads 13.0, each minor additive | core | benchmarks, profiling tools | Current |
| Cache manifest | JSON with a schema | core | core on other machines | Accepted target |
| Benchmark record | JSON lines with a schema, `record.schema.json` version 17.4, which reads 14.0 | benchmark harness | benchmark comparisons, the execution measurement, every backend's speed claims | Current |
| Operation counts | JSON lines with a schema, `counts.schema.json` version 1.2, which reads 1.0 | benchmark harness | the bar's verdict, every report of a build's filesystem, mount and connection work | Current |
| Cargo critical path | JSON lines with a schema, `cargo-path.schema.json` version 6.0 | benchmark harness | every report setting Shikumi's critical path beside Cargo's | Current |
| Overhead fixture graph | JSON with a schema, `overhead-units.schema.json` version 4.0, which writes its version as `{"major", "minor"}` like every other contract | benchmark harness | the execution measurement | Current |
| Cores record | JSON lines with a schema, `cores.schema.json` version 2.9 | benchmark harness | every breakdown of a gate's, a job's or a reading's CPU by step, and of its storage I/O by process | Current |

Eleven contracts are current:

- the five benchmark contracts, with their schemas in `bench/schema/`;
- the build trace, owned by `shikumi-trace` with its schema in `crates/trace/schema/`;
- the registry document, the serialized declarations, each evaluation's answer and the toolchain
  context, with their schemas in `crates/registry/schema/`;
- the lock, with its schemas in `crates/lock/schema/`.

## The build trace

A trace is a header line, then a line per run of a step, then a line per unit, then wait lines, then
wake lines, and it ends with a build line. Every time is on the monotonic clock from the trace's
start.

### The header

The header holds when the trace started on the Unix clock and on the machine's monotonic clock, which
puts the spans on the clock of whatever process timed the build.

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
it stopped, and says it stopped. So a release part way through a pair's process that was then stopped
has a span to name, and a failed build's trace reads like any other.

A span timed on the build's runtime thread also gives that thread's time on a CPU and its run delay,
the time it sat runnable waiting for a CPU, read from its schedstat beside the span's start and end. A
queue asked for or granted on that thread gives the same counters beside its ask and its grant. A span,
ask or grant read on another thread or in another process gives none.

### Unit lines

A line per unit says which executor ran it, and whether as one process with its pair, or that it was
reused. Where its program said, it gives when the tool it runs started and exited: the Rust builder
stamps rustc's start and exit on the clock the trace reads and prints them in a line the backend
names, which the engine keeps out of what the program printed.

The same line holds each part of the unit's setup and of its program's work around its tool, and each
bounded resource the unit held, with when it was granted and given back. Its unmounts part also says
how many of its slot's last entries it took down and the CPU its slot's process spent on them. Beside
the part's wall time, that tells work from waiting, on the kernel's mount lock among others.

A unit that ran and whose derivation is marked as giving different bytes from one build to the next
says so on its line, with how that was found: a rebuild of it met an earlier build's other bytes, or
the push's check built it twice and got other bytes. That's why it got no cutoff or cache hit though
nothing it reads changed.

### Wait lines

A wait line is written for each stretch something on Shikumi's side waited, in the order the waits
ended. It says what was waited on, where in the code the wait came from, what it waited for where
that has a name, and when it was asked for, began and ended. Only a job begins after its ask, when
a pool thread takes it up.

| Kind | Written for | Recorded by |
| --- | --- | --- |
| `job` | a blocking or data-parallel job one of the build's watched tasks awaited, named by the call that started it | the wake that hands the job's result over, on the job's thread |
| `lock` | every take of a lock file's lock, from the ask to the hold, whether another holder had it or not | the hook the taker gives the lock's one taking function |
| `database` | each sleep of the state database's busy handler retrying a statement another connection held up | the observer the build opens the database with |
| `sleep` | a wait made on purpose, `shikumi_parallel::sleep` on the runtime or `pause` in a job, named by its call | the job's wake, or the watched poll it ended in |
| `busy` | a poll of one of the build's tasks that held the runtime's thread past 100 µs, named by where the task was watched | the watched task's poll |

A job awaited by a task nothing watches is recorded by no one. A lock wait line, which traces before
13.8 wrote for a take another holder held up, reads as a `lock` wait line.

Every watched task gets a number in its trace, and each wait line and span names the task it was made
for: a job's line the task that started it, a busy poll's the task polled, and a sleep, a lock take, a
retry or a span the task being polled, or whose job was running, as it was recorded. So a reader can
tell a step's own waits from the waits of the tasks running beside it. A line nothing watched made
names none.

### Publish and landing lines

A publish line is written for each session snapshot a build or its worktree's owner wrote into
Shikumi's cache, after the wait lines. It names the unit whose run left the session, the seed that run
started from, which of the two wrote it, the NAR's bytes, and two intervals: writing and hashing the
NAR into its file, then syncing that file. A landing line follows for each batch of them named and
recorded: who landed it, how many snapshots, the sync of the cache's names, null where every one was
in the cache already, and the state database's commit. The seeds are the engine's own set, `own`,
`own-copy`, `snapshot` and `empty`, which the build's hand-over to its owner names too.

### Wake lines

A wake line is written for each time the build's runtime thread parked and came back, and for each
input the gatherer took, saying which arm of its wait took it. The runtime's park and unpark hooks
record the thread's, and whether it blocked. Linux counts the thread's voluntary switches: one counted
since the park means the thread waited, while none means the runtime's driver had an event ready at
once. A kernel that keeps no such count leaves it unmeasured.

Each unpark also says what woke the thread. The build's root future and each task the engine's
scheduler spawns are wrapped so their wakers mark, as they fire, where the wake came from: another
thread, the blocking pool, the data-parallel pool, or Tokio's driver on the runtime thread itself. The
driver covers I/O, signals and timers without saying which, since Tokio's stable API doesn't.

The first mark since the last unpark is the one written, and a mark from a job of either pool also
names the file and line of the call that started the job. With none, the unpark hook names a task no
wrapper watches that another thread woke, which waits in the runtime's global queue, or calls the wake
unseen. So a reading puts each wait of the runtime thread on what ended it, with no profiler beside
the build.

### The build line

A build ends its trace with a line saying the source and output bytes it sent. When it keeps
incremental sessions, the line says how many work products those took from the sessions they were
seeded with, since a session is kept after its unit's line.

The line names every store path it added: the engine records each where it adds it or has it built,
and the paths its roots' links gained, so a measurement can delete what each of its jobs made. It names
the outputs it handed Shikumi's cache and how it placed its executables, and an owner's names what it
copied to the cache's disk tier. A build that fails still writes its trace, ending in a failed line
that names what it added before it stopped.

Its steps are the same closed set a benchmark record's buckets name, so a measurement and a trace of
the same build agree.

## The state database

The state database isn't a contract: no other program reads it. It's the core's internal state, with a
versioned schema and migrations so a newer Shikumi opens an older database.
