# Reading a job

These readers take a job's `--records` and the traces it kept, and break its Shikumi builds down
after the fact: where a late step's time went, whether a build kept its outputs off the store, and
how its units' tool time splits by how they ran. `bar thread` reads a single capture instead, for any
thread it followed.

## Late steps broken down

`shikumi-bench bar late` splits every step past the late bound of every Shikumi build by what the
build's runtime thread was doing over it. A step its wait for a CPU keeps from being late is marked.
Each part comes from a record that covers it, and what no record covers is the remainder, on its own
line and never in a part.

### The parts

| The thread was | Named by |
| --- | --- |
| running, with per-thread cpu-clock captures given with `--cpu` | what its samples in the stretch ran, each sample naming the time nearer it than its neighbours, each part counting its samples, and a stretch with none saying so |
| running, without them | the innermost frame of Shikumi's own crates on the thread's stack at the switch-out that ended it, or, on a stack with none, how many user frames it was unwound to and the outermost of them |
| off its CPU | that switch-out's kernel chain and, where the thread's own capture has its stack, the two innermost user frames it blocked in and the Shikumi frame that called them |
| parked, in epoll's wait or between a park and an unpark line of the trace | the wake that ended it and, for a pool's job, the file and line that started it |
| not observed | the record that wasn't there |

For a futex wait off its CPU, the other threads of its process seen in the allocator meanwhile are
named too, when a per-process capture of it is given with `--threads`. A parked stretch is also
named by the path of each lock a lock wait line of the trace says was waited for over it.

A thread Shikumi starts names itself by where it did, and a park its wake ended is named by that
site. A park ended by a wake from a blocking-pool job or a thread, that no wake site, lock wait or
kernel chain names, is a remainder of its own, on a line of its own.

### The captures

The switch records are a system-wide capture of context switches with kernel chains, `--switches`,
and the stacks are per-thread captures, `--stacks`, both on the monotonic clock.

The bench reads the system-wide capture itself, on every core. It reads within the late steps'
windows, and further around any step whose runtime thread's switches don't reach its start or end,
up to the ends of the step's build. Its kernel frames are named from this boot's `/proc/kallsyms`,
so a capture from another boot is refused.

The stacks are read through `perf script` from `--perf`. How many bytes of the user stack each
capture copies is printed, since no stack is unwound past that copy. A capture that can't be read is
not observed, naming why.

### Wakeups

With `--wakes`, a system-wide capture of `sched:sched_waking` with kernel chains, a stretch off its
CPU is named by the wakeup that ended it, its waker's task and kernel path. From the wakeup to the
switch-in is a part of its own, runnable and waiting for its CPU. A build the capture covers whose
stretch has no wakeup of it says so. Recording it needs read access to the kernel's tracing
directory, `/sys/kernel/tracing`.

### What it prints

1. One table, by row and candidate and then by kind of step.
2. Every step past the bound with its parts, and its split by the runtime thread's scheduler counters
   into on its CPU, waiting for a CPU and parked, with a remainder line, or why it isn't split.
3. Per build, each wait for admission on its critical path, with the time a build slot sat free over
   it and the longest such stretch.
4. On stderr, how long its reads took.

## A thread's whole window broken down

`shikumi-bench bar thread --capture <file>` breaks down each thread a per-thread perf capture
followed, or each `--tid`, over its window, with no trace, the bench's own threads included. The
capture is recorded with `--switch-events` and kernel chains on its context-switch samples, and read
through `perf script` from `--perf`.

| Option | Window |
| --- | --- |
| none | from the thread's first record to its last |
| `--from-ns`, `--to-ns` | that span, on the capture's clock |

| Part | Means |
| --- | --- |
| on its CPU | running |
| waiting for a CPU | after a switch-out that left it runnable |
| off its CPU | named by the kernel chain of its last context-switch sample before the switch-out, past the scheduler's frames and cut to `--frames` of them |
| a switch-out no sample came before | a part of its own |
| remainder | before the thread's first record, past its last, and from a lost record to the thread's next |

Each part counts its stretches. A capture that holds no switch records, or whose switch records perf
printed a different number of than the file holds, is refused.

## What a build kept off the store

`shikumi-bench bar structure` checks each Shikumi build against what Shikumi's cache promises it:

- it sent no unit output's bytes to the store;
- it added, held or rooted no output any build of the job handed Shikumi's cache, the untimed builds
  that led to it included;
- it placed no executable by copy where the memory root's filesystem runs programs.

A short-memory row's build also worked on disk as it started short of the reserve. Its build line's
`short` says so of its run directories and the copies it handed alike, with every unit it ran a tool
for seeded from its session. Its record says its sessions were in memory, by their link and by the
memory root's record, as it returned and once its owner was done. An edit-beside-owner-copy row's
build started while an owner of its worktree was at work, as its record says.

It prints each check's builds held, broken and not observed, names every broken one, and fails when
one is. Beside the checks it prints, for each build untimed builds came before, whether an owner was
at work as it started. It also prints each build's owners' landing: the snapshot bytes and output
bytes their line says they copied, and the snapshot publishes from their spans, over their window
from the first's start to the last's end and summed.

## Tool time by how units ran

`shikumi-bench bar units` sums each Shikumi build's units' tool intervals by how they ran: by
derivation, or in the owned sandbox fused with their pair or apart, seeded from a session or not.
Within each, it splits them by the work their program did, from the step their spans time it as,
or says a unit had no program span.

Per row and candidate it prints the builds' memory words. Then, for each way a unit ran and work, it
prints how many builds ran one that way, its units and its tool seconds a build, median and range,
and how many of those units carried no tool interval. An unpack runs no tool, so its units never
carry one. A tool interval that ends before it starts fails the read, naming its unit, and so does a
unit whose spans time two works.

## A capture's records counted

`shikumi-bench perf-stats <file>...` counts each perf.data file's records by type on every core. It
writes, beside each as `<file>.stats.txt`, the totals `perf report --stats` prints, which perf counts
on one thread. A file it can't count gets its error there instead, and one of compressed records is
refused, since the events inside them aren't counted.
