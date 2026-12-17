# Reading a job

These readers take a job's `--records` and the traces it kept, and break its Shikumi builds down
after the fact: where a late step's time went, whether a build kept its outputs off the store, and
how its units' tool time splits by how they ran. `bar thread` reads a single capture instead, for
any thread it followed.

<!-- long-page: one job's readings, read across, whose headings the bench's tests hold -->


## A build's timeline

`shikumi-bench bar late --records <file> --traces <dir>` prints each Shikumi build's timeline from
its trace alone. Every step is in a stage: start, inputs, units, sessions or end. A step is late
when it started, or asked for a resource, more than the late bound after it was ready, once its wait
for a CPU is taken off. Its stretch from ready to start is placed on what the trace says was waited
on over it, and what no line covers is unaccounted, so the parts always add up to the stretch.

```text
cold c round 0, start: state
    ready at 10.0 ms, started at 30.0 ms: 20.0 ms late
        10.0 ms  lock: /state/ingest.lock, from an unnamed call
         5.0 ms  job: running, from crates/engine/src/ingest.rs:312
         5.0 ms  unaccounted
```

### What a stretch is placed on

A step takes the busy and held polls of every task, since they held the thread every task runs on,
and every other wait only of its own task. An instant two lines cover goes to the first in this
table.

| Part | Comes from |
| --- | --- |
| busy | the own work of a poll of one of the build's tasks that held its worker past `BUSY`, 100 µs, as much as its readings show it ran on its CPU, named by where the task was watched |
| held | a poll of any task on the build's runtime that held its worker past the late bound, named by where the task was spawned, held or unsure as [no wait without a reason](../architecture/scheduling.md#no-wait-without-a-reason) says |
| polled | the rest of a busy poll, which ran or was off its CPU, named as its busy part is |
| database | the state database's busy handler retrying a statement another connection held up |
| lock | a lock file's take, from the ask to the hold, whether another holder had it or not |
| sleep | a wait made on purpose through `shikumi_parallel::sleep` or `pause`, named by its call |
| job | a blocking job's run, named by the call that started it |
| job waiting for a pool thread | a job handed to its pool and not yet taken up |
| the daemon's step, or the step's program | another program's work, as a span of the late step's own unit or of the whole build times it |
| unaccounted | no line |

### What it prints

It opens with a few sentences: how many steps started late across the builds and their time from
ready to start, how much of it no trace line places, and the stage and workspace most of it was in.
They name the part most of that went to, which names the call site where the trace has one. Where a
build's gap to Cargo is known, they also give the widest gap, slower or faster in words, and what
the handoffs on its critical path took. Its sentences wrap to a terminal's width, so a pager that
cuts long lines cuts none of them. Every table after lines up in a terminal, its units in its
headers, times to the tenth of a millisecond or the hundredth of a second.

1. Per stage and workspace, side by side: the steps its builds ran, the late ones, their time from
   ready to start, the longest, and the part most of it went to.
2. Every late step with its stage, when it was ready and when it started, its wait for a CPU, and
   each part.
3. How many steps were past the bound but not late once their wait for a CPU is taken off.
4. Each build's cores, as its record's build slots give them, how many core-seconds a program ran
   on, and every idle core-second split by why: nothing was ready (`idle, none ready`), the plan's
   shape, or a ready step hadn't started (`idle, work waiting`), the build's own overhead, with the
   part on the critical path apart (`on the path`). A build whose record names no slots says its
   cores aren't recorded.
5. Per build, the ten steps that waited longest while cores sat idle, each with its idle core-time,
   whether it's on the critical path, and its wait placed as a late step's is.
6. Per build, how it went against Cargo's build in the same row and round, slower or faster by how
   much, beside the handoffs on its critical path: their count, the handoffs' median, shortest and
   longest, and their sum. Once any build was slower than Cargo's, it adds the gap per handoff and
   the gap the handoffs leave to place elsewhere; a faster build has no gap to place.
7. Each handoff on the critical path, cut where the program said its output was written, where the
   output released the dependent, where the dependent was ready and where it started, each stretch
   with what held it. A fused pair's handoff starts where Shikumi read rustc's metadata line; the
   time from rustc writing the line to the read isn't in the trace.
8. The critical path inside its units, after the handoff into each: every unit that queued 1 ms or
   more on it, and its last unit, each with its queues, its steps and the remainder neither covers.
9. Each build's trace lines, and its wait lines by kind, which the recording's cost is counted by,
   its blocking pool's threads as it began and as it ended, and the threads it started outside its
   pools and those still running as it ended, where its build line says.
10. On stderr, how long its reads took. A read that runs past a second also says, each second while
   it runs, that it's still reading, so a long read never looks like a hang. The report on stdout is
   the same whether or not that shows.

## A late step's kernel side

With a system-wide capture of context switches with kernel chains, `--switches`, on the monotonic
clock, `bar late` also splits every step past the late bound by what the thread that started it was
doing over it, after the timeline: a runtime worker, or the thread the trace says a step started
off the workers on. This is what a late row is run again alone for. Each part comes
from a record that covers it, and what no record covers is the remainder, on its own line and never
in a part.

| The thread was | Named by |
| --- | --- |
| running | on its CPU; what it ran is the timeline's busy and job parts |
| off its CPU | that switch-out's kernel chain past the scheduler's frames, to where the thread entered the kernel |
| parked, in epoll's wait or between a park and an unpark line of the trace | the wake that ended it and, for a pool's job, the file and line that started it |
| not observed | the record that wasn't there |

A parked stretch is also named by the path of each lock a wait line of the trace says was taken over
it. A thread Shikumi starts names itself by where it did, and a park its wake ended is named by that
site. A park ended by a wake from a blocking-pool job or a thread, that no wake site, lock wait or
kernel chain names, is a remainder of its own, on a line of its own.

The bench reads the capture itself, on every core. It reads within the late steps' windows, and
further around any step whose worker's switches don't reach its start or end, up to the ends of the
step's build. Its kernel frames are named from this boot's `/proc/kallsyms`, so a capture from
another boot is refused.

A capture that also records user chains, `-g` without `--kernel-callchains`, names an off-CPU
stretch by the code it was called from as well: its innermost user frames, each named from the
symbol table of the file its process had mapped there, demangled, without debug information. The
file is read where the capture's mapping record says, and a file whose inode isn't the one mapped
names no frame. The device isn't compared, since the one the kernel records for a mapping needn't be
the one `stat` gives the file, as on btrfs. A frame-pointer walk gives frames only as far as the
code keeps its frame pointers.

A stretch whose worker was parked when its step became ready names that park from the trace's wake
lines: when it began and ended and what ended it, and which of the build's other workers weren't
parked then and could have taken the step. Which worker Tokio notified for the step's task, and when
the kernel woke the parked one, aren't in any record, and the line says so.

With user chains, a stretch spent waiting in a futex also names who held the lock. The code that
took it is the first frame of the wait's user chain past the C library's call and the standard
library's lock. A thread of the build switched out inside that same code, and not waiting itself,
while the stretch ran, or as long again before it, is named as holding it, with where its kernel
chain says it was. A holder that held the lock on its CPU throughout never switches out, so the line
says no holder switched out inside that code.

### Wakeups

With `--wakes`, a system-wide capture of `sched:sched_waking` with kernel chains, a stretch off its
CPU is named by the wakeup that ended it, its waker's task and kernel path. From the wakeup to the
switch-in is a part of its own, runnable and waiting for its CPU. A build the capture covers whose
stretch has no wakeup of it says so. Recording it needs read access to the kernel's tracing
directory, `/sys/kernel/tracing`.

### What the thread ran

With `--cpu`, a system-wide capture of `cpu-clock` at a fixed period with kernel chains, on the
monotonic clock, `bar late` names what each late step's worker ran, which a switch capture can't,
and what each held poll's worker ran over its hold, under the step its task held under or between
its task's steps. Record it with `perf record -a -e cpu-clock -c <ns> -g --kernel-callchains -k
CLOCK_MONOTONIC --no-buildid`. A capture sampled at a frequency is refused by name, since its
samples stand for different times.

Every capture the bench reads is recorded with `--no-buildid`. Without it, perf ends a recording
with a pass over every event it wrote to collect build IDs, on one core (perf 7.3.1,
tools/perf/builtin-record.c, `record__finish_output` and `process_buildids`), which on a large
capture holds the run long after its last build. The bench names kernel frames from `/proc/kallsyms`
and files from the capture's MMAP records, so it reads no build ID.

Each sample inside the step is in the kernel, named by its kernel chain to where the thread entered
the kernel, or in the program, and each stands for one period. The rest of the step, off its CPU or
between two samples, is the remainder. A step's worker is the thread its counters name. In a trace
from before workers, it's the `shikumi` main thread that took that name last before the build's
trace began, so an owner started after it isn't read as the build.

### What the kernel side prints

1. One table, by row and candidate and then by kind of step.
2. Every step past the bound with its parts, and its split by its worker's scheduler counters
   into on its CPU, waiting for a CPU and parked, with a remainder line, or why it isn't split.
3. Per build, each wait for admission on its critical path, with the time a build slot sat free over
   it and the longest such stretch.

What each of those waits waited behind is [a reading of its own](admission.md).

## What a build met of the machine's memory

`bar faults` reads each timed build of a job, Shikumi's and Cargo's in the same rounds, from two
system-wide captures on the monotonic clock, the job's `cores record`, its kept traces, and a copy
of `/proc/self/mountinfo` taken while the captures ran, `--mounts`. One capture is every major fault
with its address, `perf record -a -e major-faults -c 1 -d --no-buildid --no-buildid-mmap`, and one
every context switch, `perf record -a -e context-switches -c 1 --no-buildid`. A build is the process
the bench started inside its timed step and every process whose parents lead to it, from its exec's
COMM record for its record's wall. The builds are read side by side, on every core.

For each build it prints the wall, its major faults and its switches. Then the time its threads
spent switched out before their faults, and by file each fault's region and that time. A fault's
file is the region its process, or the parent it forked from, had mapped at the fault's address,
from the capture's MMAP records. Each file has a place, from its mapping's device in the mount
table:

| Place | The device's filesystem | A fault there is |
| --- | --- | --- |
| memory | a tmpfs, such as `/dev/shm`, where the memory root is | a page brought back from swap |
| disk | any other | a read of the file |
| unknown device | not in the table, such as a mount only a build's sandbox had | not named |
| no device recorded | none: the mapping's record carried the file's build ID in its place | not named |

perf puts a file's build ID where the device goes whenever it can read one (Linux v7.3.1,
kernel/events/core.c, `perf_event_mmap_output`), unless it's told `--no-buildid-mmap`, which the
fault capture is recorded with for that reason. A bind mount keeps its source's device, so a session
bound at `/build/incremental` has the place of the directory it's bound from.

The same figures follow for the build's first 50 ms, and for each step of a Shikumi build that
started late, over its stretch from when it could start to when it did, on the worker that started
it alone.

A fault's stretch runs from its thread's switch-out to its return on the fault's CPU, which the last
switch-out there marks. It counts only when the thread came back within 1 ms of the fault's end.
Each limit is printed beside the figures:

- a fault that blocked twice keeps only its last stretch, so it reads short;
- a fault with no such stretch, one that didn't block or whose stretch wasn't recorded, is counted
  apart, not as nothing;
- a context switch's sample doesn't say whether the thread was preempted, so a preemption inside a
  fault's handling is counted in its stretch.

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
`short` says so of its run directories, its runs' sessions and the copies it handed alike. Its
record says the worktree's sessions were all at rest on disk once its owner was done, nothing of
them left in the memory root. How its units seeded isn't held to anything here: a unit whose key has
no session, or whose seed doesn't check out, runs unseeded wherever its session is, and `bar units`
shows how each one ran.

An edit-beside-owner-copy row's build started while an owner of its worktree was at work, as its
record says.

It prints each check's builds held, broken and not observed, names every broken one, and fails when
one is. Beside the checks it prints, for each build untimed builds came before, whether an owner was
at work as it started. It also prints each build's owners' keeps from their spans, over their window
from the first's start to the last's end and summed, and the output bytes their line says they
copied.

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

## What a build changed of its sessions

`shikumi-bench bar session-changes --manifests <file>` reads the manifests a bar's
`--session-manifests` took, and sets each Shikumi build's against the one before it in the same
round. It counts only the rustc sessions the later manifest has and the earlier doesn't: the
sessions the build's units finished. Each of their files is classed against the earlier manifest's
files in its slot, by its name with rustc's session component taken out.

| Class | The file |
| --- | --- |
| `shared-inode` | is a file of the earlier sessions, which rustc linked |
| `same-bytes` | is another inode with the bytes of a file of its name |
| `changed` | has a name there, with other bytes |
| `new` | has no name there |

For each build it prints the new sessions and their slots, then each kind of file's bytes, count and
share in each class: dep graph, query cache, work products, objects and the rest, and each class's
share of all of them. The manifest is a published schema at version 1.0.

## Each unit's compiler against Cargo's

A bar job run with `--comparison` builds both sides with the checkout's `comparison-toolchain`,
whose `rustc` is the bench's `rustc-timer`, and gives Cargo that rustc as `RUSTC`. The timer runs
the real rustc beside it and writes one line per run on stderr: its arguments, its environment, its
wall on the monotonic clock and the CPU `wait4` gave back. That line passes through the Rust builder
and through Cargo as text, and `--traces` keeps each tool's stderr per round. The comparison job's
rows are its own, never the timed bar's.

```sh
shikumi-bench bar compared --records <file> --traces <dir> --candidate <shikumi build>
```

`bar compared` joins the two tools' runs by crate, version, crate type and test flag, a fused pair's
one rustc against Cargo's one. Per unit and tool it prints the median and spread of wall and CPU
over the rounds, and a unit differs only where the medians differ by more than both spreads. A wall
that differs at equal CPU reads as the slower tool waiting inside rustc, and a CPU that differs as
different work; a spread much wider under one tool is named. Below five rounds no unit gets a
reading.

A run is on Shikumi's critical path where the path's spans name its package and version and most of
its wall falls inside the path's stretches.

It opens with a few sentences, wrapped to a terminal's width. The first says how much slower or
faster Shikumi's cold build was than Cargo's, in words and seconds, from the job's records: the
median over the rounds that hold both. Then, summed over every unit both tools built, how much
slower or faster Shikumi's rustc was, and the same over the critical path's units alone. Those are
rustc's own walls added up, which overlap across cores, so they say where the build's time went
rather than how long it took.

The opening then gives how many units were slower under Shikumi, the five slowest's share, and the
three units that carry most of the path's difference. Each of those comes
with its two walls, its two CPU times, its reading, and the flags and variables that differ for it
alone, the first eight named.

Below that, every unit both tools built sits in a table lined up for a terminal, the most Shikumi
lost first: whether it's on the path, which way it went and by how much, each tool's wall and CPU in
seconds, and its reading. Each wall's spread is a column of its own once there's more than one
round, and the reading once any unit has one. Then come the units only one tool built or ran twice
in a round, and the arguments only one tool gave and the variables that differ, first those alike
for every unit, then each unit's own.

Only what the tools asked rustc for differently counts as a difference. Paths and hashes are cut to
names, and a variable only one side has is named without its value. `CARGO_MANIFEST_DIR` and
`CARGO_MANIFEST_PATH` compare as the package they name, since Shikumi's are in the store and Cargo's
in a checkout. A `-C` flag that spells out rustc's default reads the same as leaving it off:
`opt-level=0`, debug assertions on at opt-level 0, and overflow checks as debug assertions have
them.

While it reads the kept traces, a read that runs past a second says on stderr, each second, that
it's still reading. The report on stdout is the same whether or not that shows.

## The reserve's margin

A build stops its runs in memory once a reading of the machine's available memory falls under the
2 GiB reserve plus a 1 GiB margin, read every 100 ms while a run is in memory. The margin is held
against these readings. Each is the lowest one-second `MemAvailable` a job's minute lines gave while
a jj v0.47.1 cold build ran, beside what the build's trace says the reserve did.

| Job | Lowest available | What the reserve did |
| --- | --- | --- |
| a cold row, one round, with per-thread captures of the runtime thread | 3.11 GiB | drained: 965 units ran with their session on disk, and no run was stopped |
| a cold row, one round, with the build's timeline and no capture | 11.44 GiB | used: no run was stopped and no session placed on disk |

In the second job the drop was the memory root's own pages. Over Shikumi's build, as the minute
lines gave it, `MemAvailable` fell 10.8 GB while `Shmem` rose 10.3 GB and the root 10.5 GB.
Anonymous pages moved 0.65 GB and the slab stayed near 1 GB. The root's pages, the runs' and
sessions' files in the memory filesystem, are what a run in memory spends, and they're what the
reserve's readings count.

## The reserve's charge

A run placed in memory is admitted only if the reading covers the reserve, the margin and 32 MiB for
it and for each run of the build already writing there. So the charge decides how many runs go to
memory before the readings have to hold the reserve. It doesn't bound what they write between two
readings. The memory filesystem's use, which `cores record` samples every 100 ms, with 16 slots:

| Build | Largest rise between two samples | 99th percentile |
| --- | --- | --- |
| the generated workspace's 13 rows, one round | 26.8 MiB, and 35.6 MiB in another round | 17.2 MiB, 19.2 MiB |
| tree-sitter v0.27.2's cold build | 123.0 MiB | 20.3 MiB |
| jj v0.47.1's cold build | 510.4 MiB | 22.3 MiB |

One seeded run of the generated workspace's public-signature edit, alone, grew the filesystem by 9.9
MiB at most. A large crate's run writes far more than its charge in a burst: jj's largest is sixteen
runs' charge in one sample. What holds such a burst is the 1 GiB margin, about twice jj's, and the
readings every 100 ms, which stop the newest run in memory whatever it was charged. No build above
drained or had a run stopped.

## What the timeline costs

`shikumi-bench trace-cost` times the recording path alone, on one thread, the way each of a build's
workers pays it, with the machine's load before and after. A build's share is these costs times its
counts, which `bar late` prints per build.

| Cost | ns, over 200,000 repetitions |
| --- | --- |
| recording one wait line | 42.5 |
| writing one wait line | 47.9 |
| what watching adds to one poll | 80.7 |

The load was 2.48, 14.11 and 16.42, just after a jj v0.47.1 cold round. That round's Shikumi build,
252.16 s of wall and 2863.5 CPU s, wrote 96,142 lines, 19,521 of them wait lines: 16,816 jobs, 2,043
sleeps, 660 busy polls and 2 lock takes. Its wait lines cost about 1.8 ms, seven millionths of its
wall and less than one of its CPU time. Nothing counts a build's polls, so the poll cost's share
isn't read.

The additions journal is measured beside them, in a directory on the filesystem a build's trace
goes to: one write to its file for each addition. It cost 2636.1 ns an addition over 200,000, on
btrfs, the load 10.55, 9.93 and 9.10. A cold build of the generated workspace adds 241 paths, so its
journal costs about 0.64 ms.

## A capture's records counted

`shikumi-bench perf-stats <file>...` counts each perf.data file's records by type on every core. It
writes, beside each as `<file>.stats.txt`, the totals `perf report --stats` prints, which perf
counts on one thread. A file it can't count gets its error there instead, and one of compressed
records is refused, since the events inside them aren't counted.
