# The benchmark harness

The benchmark harness is a maintained component, the `shikumi-bench` crate in `bench/`, and it's
current. It owns the native-tool baselines and the benchmark contracts in
[the contracts table](contracts.md). The workspaces it builds come from
[the fixture generators](harnesses.md#the-fixture-generators), which it shares with the conformance
harness. Every speed claim in Shikumi is measured through it.

What it gives you: [the benchmark harness](../bench/README.md).

## Counted rounds

After its timed rounds a bar runs counted rounds, in which every build of both candidates runs under
`shikumi_sandbox::count`. A seccomp filter on the build's thread hands each sync, create, unlink,
rename, mkdir, rmdir, mount, unmount and connect its process tree makes to a listener, which counts
it by the program that made it and lets it go on. Counting slows every call it counts, so a counted
round gives counts and no timings, and the verdict sets each row's counts beside Cargo's, per crate
the scenario builds.

## What a measurement measures

A measurement measures one checkout. The bench builds that checkout's own flake outputs, fetched as
Git tracks the checkout: its `shikumi` package, built with the release profile, and whichever of its
Rust toolchains `--toolchain` names, `rust-toolchain` or a release's `rust-toolchain-<version>`, the
builder every Rust unit runs among it. A `--shikumi` or `--toolchain` that isn't one of those store
paths is refused, naming each the checkout builds, so no row measures a binary or a builder the
checkout doesn't make. Cargo's side builds with that toolchain's own `cargo` and rustc. Every record
and count of the run names them, with the digest of the checkout's diff from its commit, in a field
earlier records omit, which is why it's additive.

A diagnostic can place a Shikumi build's own directories elsewhere, one typed set of them the
options, the records and the verdict all read. A placement is a build's, so a run can time the
layout Shikumi makes and a placed build of the same checkout in the same rounds. The placed build's
records name the placement in another additive field, its candidate's name carries it, and the
verdict never judges its rows.

The verdict judges a row on its pairs, Shikumi's wall minus Cargo's in each round the two built one
after the other, so load that slows a round moves both halves together. There's one definition of
the pairs, read by the verdict and its table.

## A build's timeline

`bar late` reads each kept trace into its timeline, from the trace's lines alone, through the trace
crate's `place`, the one rule a reader and a page use. Each step's stage comes from its step and the
build's quiet grant, since a build's state and holds come at both its ends. Each step past the late
bound has its stretch from ready to start cut wherever a line it can take starts or ends inside it:
a busy poll of any task, since it held the thread every task runs on, a job, sleep, lock take or
retry of the step's own task, and another program's span of the step's unit or the whole build. Each
piece goes to the one cause that says most of what held it, and a piece no line covers is
unaccounted, so the parts add up to the stretch by construction of the cuts, never by a remainder
taken off. A wait of another task isn't the step's, however long it ran beside it.

A busy poll's own work takes no more of a stretch than its line's readings show it ran on its CPU
there. The rest of the poll was
on its CPU or off it, so it ranks below the held line, whose wait for a CPU may be where it went.

The wait lines are what make the stretch the trace's own. A watched task records each blocking job
it awaited, from the wake that hands the job's result over, and each poll that held its worker past
`BUSY`. Lock takes and the database's retries are told by the state crate's hooks, and every
deliberate wait goes through shikumi-parallel's `sleep` or `pause`, which the gate's `lint-sleeps`
holds. Lines are found by their start, from a search that reaches back by the longest line, so
placing every late step costs a search and the few lines near each.

A poll past `BUSY` reads its thread's counters once, at its end, against the worker's latest
reading, a park's or a step's, so its line bounds its own work's time on a CPU rather than stating
it. Reading the counters at every watched poll's start and end would make it exact, but a cold
build of the generated workspace makes about 21,000 watched polls, and at about 0.6 µs a read that
costs it about 25 ms, against under half a millisecond for the polls past `BUSY` alone.

The same trace gives a build's idle cores, through the trace crate's `idle`. The cores are the build
slots its record names, since the trace holds none, and a core is busy while a program's span runs
on it. The build's wall is cut wherever a program or a ready step's wait starts or ends. In each
piece, the idle cores are the plan's shape when no step was ready, and the build's own overhead when
one was, apart again when a waiting step is on the critical path. A waiting step's wait is placed by
the same cuts a late step's is, so the steps named beside the idle time say what held each.

The trace crate's `handoffs` walks the critical path for each place where one unit's output releases
another's step. The first moment is the tool's exit from the unit line, or for a fused pair the read
of rustc's metadata line, which the dependent's part-way release carries. Then come the release, the
dependent's readiness once its queued resources were granted, and its start. The stretch before the
release goes to the releasing unit's steps, the queued one to its resources, and the last is placed
as a late step's is. The bench sets the handoffs' sum beside the build's gap to Cargo in its row and
round, from the job's records.

A handoff ends at the dependent's first span, so the trace crate's `insides` walks the same path for
what each unit's own steps and queues hold of it after that, with what neither covers as a
remainder.

## Breaking a late step down

With a system-wide capture, `bar late` also breaks each late step down by its worker's side of the
kernel, for a late row run again alone. It takes every step past the trace's late bound, marks those
its wait for a CPU keeps from being late, and cuts each one's stretch at every record's edge. Each
piece goes to the one part its record gives it: the park and unpark lines of the worker that started
the step, and that worker's switch records. A worker's parks and switches say nothing of another's
stretch, so each step is read on its own worker, which its counters name.

A park is named by the wake that ended it and, for a pool's job, the file and line that started the
job, so parts group by both; a piece a lock wait line covers names that lock's path. A piece no
record covers is the remainder, kept apart from every part, so a breakdown never sums by
construction. A park a blocking-pool job's wake ended that names no site, under no lock wait and
with no kernel chain, is a remainder of its own beside it, since the parts give it a kind and
nothing else. A piece no record was there for is not observed, naming which.

A worker is found in the capture by its thread id, among the threads named `shikumi-runtime`. In a
trace from before workers, whose counters name no thread, it's the `shikumi` main thread the capture
saw most inside the build's trace. With a wakeup capture, a stretch off its CPU is named by the
wakeup that ended it, its waker's task and kernel path, and from the wakeup to the switch-in is the
thread's runnable part. `bar late` also sets each critical-path wait for admission beside the build
slots held over it, on the path `shikumi_trace::path` walks, the same one the critical path's
breakdown reads.

Each step's lateness is also split by its worker's counters, from its last reading by the time the
stretch began, at a step, a queue or a park, to where it ended, its own start or its ask. The parts
are on its CPU, waiting for a CPU, parked as the rest, and as remainder any growth past the
lateness. A trace that records none, or a stretch without readings at both ends, says why.

A cpu-clock capture is read the same way, within the late steps' stretches only, its period from the
capture's header, each step on its worker's thread id. In a trace from before workers that's the
build's own process, the `shikumi` main thread whose name came last before the trace began.

A held poll is read as a late step is, over its own window, broken down by its worker's switches and
samples there. It's named by where its task was spawned and by the span of its task that covers the
hold, which names the step, or as between its task's steps where none does.

## Structure and units

`bar structure` reads the same kept traces for what [Shikumi's cache](cache.md) promises a build. No
unit output's bytes are sent to the store. No output any build of the job handed the cache is among
the store paths a build or its owner added, held or rooted, which their build lines name, the
untimed builds a row ran before its timed one included. No executable is placed by copy where the
memory root's filesystem runs programs, which a build line's `installed` says.

`bar units` reads the same kept traces for their units' tool time. A unit's line names no kind, so
it sums by what the trace does type: how the unit ran, the executor and, in the owned sandbox,
whether the unit's process was its pair's and whether it started from a session, and the work its
program did, by the step its spans time it as, from the action's own list of works. Both readers
find a record's kept trace through one function in the bench's trace reader.

## The cores readings

The cores record's readings in `bench/src/cores/` and the late step's in `bench/src/late/` take a
job's record, its kept traces and, where one was given, a system-wide capture, and read them after
the job. A timed build's timers are found in the record by the faults reading, and the timer reading
says what the machine wrote through each. The system-call reading and the on-CPU reading need only a
`cpu-clock` capture with kernel chains and a `context-switches` one, neither of which needs tracefs,
so they run in the timed rounds themselves.

A switch capture records each switch off a CPU, never the switch back, so it says why a thread
waited but not how long it ran. A late step the trace calls busy ran on its CPU, so the on-CPU
reading names its work from cpu-clock samples where the switch capture has nothing to say. The
daemon's switches while an ingest owner waits on it name a slow add by what the daemon waited for
rather than leaving it to a guess, and `bar hold` reads the same switches over a build's hold.

## Reading perf.data

A system-wide capture of a measured job runs to tens of gigabytes, and `perf script` decodes all of
it on one thread whatever it's asked for. So the bench reads perf.data itself. The traces are read
first, since their late steps give the windows the capture is needed in.

The data section is cut where perf ended a round of flushing its buffers, each cut checked by
walking the records after it, and the pieces are walked side by side on the data-parallel pool. Only
samples inside a window are decoded, and a thread's stretch is never drawn across the unread time
between two windows.

A capture on any clock but the monotonic one is refused, since the traces' times are monotonic and
another clock's would place every sample wrong. A lost or compressed record isn't read past
silently: the bench refuses compressed records, and places each ring-buffer loss after the last
sample on its CPU. No stretch is drawn over a loss, so the time it covers is the remainder.

### Widening the read

A switch record names only the task leaving its CPU. So a thread's state at a moment is in the
capture only as far as its next switch-out, whose CPU's sample before it says when the thread came
on, and that switch-out can lie any distance past a window.

The first walk indexes each round by the span of times its samples carry. Wherever a late step's
start or end isn't covered by one of its thread's stretches, the read widens around that step, twice
as far each time. It walks only the rounds whose times reach the new stretch, until the step is
covered or its build is read to its ends.

### A thread's whole window

`bar thread` reads one per-thread capture whole, for a thread no trace names, such as the bench's
own. A capture recorded with `--switch-events` keeps both ends of every stretch, so its records
alone give the window. `perf script` prints them in time order on one pass, which is enough at the
size of one process's capture. What it can't show is a record perf skipped, so the reading counts
the file's switch records on the pool beside the decode and refuses a capture whose two counts
differ.

## Versions it reads

The bench names every released trace version, so a record can say which one it read, and reads
traces of the trace crate's own major, 15.0 to 15.10, since every trace it reads goes through that
crate's reader. So an older campaign's traces are read by the bench of the commit that measured
them, while its records, which name the versions they read, still read here.

The bench's records are another matter, since the regression rule compares each row with the last
campaign's. It reads every record version it can map, 14.0 to 18.7, which share one shape, and each
record it reads keeps the version it was written at.

- A record before 17.0 can name the steps and the resource 13.0 dropped, `output-wait`, `eviction`
  and `output-room`. The bench reads them as they were written and refuses them in a 17.0 record or
  later.
- A record before 17.1 has no rows in copies of their own and says nothing of the machine around
  each build.
- A record before 17.2 compares every action a build ran, and its identity says nothing of coverage.
- A record before 17.3 has the machine's available memory only as each build started, not its least
  while the build ran.
- A record before 17.4 has no row held near the reserve, and says nothing of a load.
- A record before 18.0 says a short-memory row's sessions by their link and the memory root's record
  of them, which a record from 18.0 on reads as what they take at rest on disk and in the root. One
  from 18.2 on says none in the root, since no build works on its sessions there.
- A record before 18.3 names no poll that held its worker, so only its late steps can fail its row.
- What else differs between the versions is what a critical path's waits mean, so a verdict over an
  older record says which version it read and what that version charged a wait to.

## A candidate's own files

The bench changes a candidate's own files only by running that candidate. It reads a candidate's
state database from a copy made by SQLite's online backup, the source opened read-only, since
opening a database brings its schema up to the opener's version and an older candidate would then
refuse its own state.

## A job ends as it began

A job ends with the machine as it found it, however it went. As it starts each worktree and build,
it notes them, along with what it has gathered of their adds.

A job that fails waits for each worktree's owner, since an owner still at work would add after its
trace was read. It then takes every path its traces name, removes its tree and what its builds put
in the memory root, deletes those paths, and fails with its own error beside any the clean ran into.

A round that failed on what a build did, a record the checks refused or an edit the file's bytes
don't show, keeps its tree beside where it was instead, as evidence. Its lead builds' traces stay in
it, and a copy of each candidate's state database is made into it. Its roots are released first, so
it holds no store path and the deletes still take every path its builds added. The error says where
it's kept.

A back-to-back row checks each edit by the file's bytes after it, and checks the timed build's file
again as that build starts.
