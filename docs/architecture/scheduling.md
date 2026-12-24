# Scheduling

A build's units share a fixed set of build slots, one per running process, which go to the unit
heading the costliest chain. Everything around a process runs outside the slots, under bounds of its
own, and every step waits only for data it needs or a resource that's full, which its trace names.
All of it is current, in `shikumi-engine`.

What it gives you: [scheduling](../capabilities/scheduling.md).

## Build slots go to the critical chain

A free build slot goes to the waiting unit with the most work still depending on it, not to the one
that asked first. A build's units ask as they become ready, so a first-come order hands the slot to
whichever ready leaf asked first while the unit heading the costliest chain waits, and that chain's
wait is the build's.

A unit's claim is its height in the plan's graph: the summed cost of the units on the costliest
chain of dependents from it to the build's end, itself included, a fused pair's two units each the
taller one's. A unit's cost is its backend's guess before it runs, one where the backend can't tell;
the Rust backend's is [a compile's source files](rust-backend.md#a-units-cost).

That's the critical-path priority of Hu's list scheduling, weighted. It's computed once per plan in
one reverse pass over its order, linear in units and edges, with a sum past the claim's range
saturating. Cargo instead weighs a unit by the cost of every transitive dependent it has, a set of
them per unit, which grows with their product on a wide graph (`src/util/dependency_queue.rs`,
`queue_finished` and `dequeue`, the same in the Cargo of Rust 1.99.0 and of 1.100.0).

Across the builds and confirmations on one engine the one that started first is served first, so a
later build never starves an earlier one. Equal claims go by the unit's place in its plan, the same
way every time. A waiter that gives up its place is passed over, and one granted as it gave up gives
the slot back.

## A build slot is the process's alone

A unit takes its slot just before its program's process starts, or before its derivation's build,
and gives it back when that exits; a fused pair's one process holds one slot. Everything around the
run runs outside any slot: working out and seeding its warm state, setting up its sandbox, waiting
for its inputs, and addressing and queueing its output. A slot is a core for a compiler, and nothing
that waits on a disk or the daemon may hold one.

## The room for unit work

That work has its own bound, the engine's room for unit work, twice the slots and granted in the
same order, so lifting it out of the slots can't queue without limit. A unit holds a place in it
only while it does that work: from when it's ready until its setup is done, and again from when its
process exits until its output is queued.

It gives the place back as it queues for its build slot, and holds none while it waits for the slot
or while its process runs. A unit set up and waiting, or compiling, does none of the work the room
bounds, and one that kept its place there would keep a ready unit from its setup until a slot came
free. The units set up and waiting for a slot stay bounded, by admission.

A unit whose process has exited takes its place again ahead of every unit of its build that hasn't
started its setup. Its output is what its dependents wait for, so the claim for queueing it goes
first, and within each of the two the critical chain goes first, as it does for a slot.

## Admission

Admission bounds the units set up, or setting up, and not yet in a slot: what a unit sets up before
its process, its run directory, its sandbox's view and its warm session, stays held until the
process starts. A unit that will run a process takes admission before its place for unit work, in
the same order, and gives it back as its build slot is granted, so nothing it holds while it runs
counts. A unit that runs no process of its own, a node or a fused pair's metadata unit, sets nothing
up and takes none. A derivation's build sets nothing up on this machine, so it gives its admission
back before it asks for a slot. A run that has to go again, as one that ran out of room in memory
does on disk, takes it again before its place, in that order.

A unit whose first act is admission, one the build's walk made an action for and found nothing for,
with no partner to wait on, is asked for by the run's own task as soon as it's found ready, before
it has a task of its own. Its task is made at its grant, so a wave of such units waits in
admission's queue rather than as tasks waiting to be polled.

Admission is twice the slots, as many as unit work's places, so a slot that comes free finds a unit
set up while the next sets up. Half are open places and half lead places, under one lock. An open
place goes to the most urgent waiter. A lead place goes to the most urgent waiter only when it's
strictly more urgent than the line: the least urgent unit holding an open place, compared by its
build, the earlier first, and its height, its place in its plan left out. Waiters are ordered by
that same key first, so only the most urgent one is ever compared with the line.

So a taller unit made ready while the open places are held by shorter units sets up at once on a
lead place, beside them, and a unit no more urgent than the line waits for an open place. Nothing
takes an admission back: every unit keeps its place, open or lead, until its slot, so nothing a unit
sets up is ever undone for another, and no unit sets up twice for want of an admission.

That leaves a measured cost on a mixed workload. Leaves set up early keep the open places until
their slots, so the line sits at a leaf's height, and taller units that wait do so with every lead
place held, by codegen units above the line, some shorter than the waiter. On the benchmark's
240-crate rows the critical path's waits for admission spend time behind holders set up and shorter
than the waiter: the lead places don't take that share to zero. The last leaf on a row's critical
path waits in admission, not for a slot, while every build slot is held by a unit at least as tall:
a leaf at the line may not take a free lead place. [`bar admission`](../bench/admission.md) reads
both, and judges each wait against the queue's rules.

## Shared across an engine's builds

Admission and the room for unit work are the engine's, shared by every build it runs. The order
across builds is the asking build's start: an earlier build's waiter is granted before a later
one's, and nothing a build holds is taken back for another. Within one build, the unit with the most
work still depending on it goes first, so the critical chain is never queued behind work off it.

Waiting for a slot, for the room for unit work and for admission are each their own reason in the
trace: `build-slot`, `unit-work` and `admission`. A hold of a lead place says so, as
`lead-admission`.

## No wait without a reason

A step starts as soon as the data it needs exists. It may wait for only two kinds of reason: data it
needs from another step, or a bounded resource that's full. The resources are:

- every core busy, every pooled connection in use, or the state database's write lock;
- a build slot, the room for unit work, or admission;
- a session's lock, or the worktree's ingest lock;
- the build's quiet, which work that waits for its compilers to end queues for, whether for the
  last one or for [a gap](execution.md#what-runs-beside-a-compiler);
- one chunk of [the memory root's](memory-root.md) upkeep.

A step that takes two resources in turn, as a run takes its slot and then a token, asks for the
second once the first is granted.

Independent work runs at the same time, I/O on the runtime and CPU work on the data-parallel pool. A
build reads its options, opens its state, adds the sources the store lacks and has to hold, seeds a
unit's session, tidies the sessions and roots its outputs, each beside whatever doesn't need it. The
rooting's work is handed to the pool before the tidy's job starts.

Steps run as tasks on the runtime's workers, one per core the build is given, which steal ready
tasks from each other. A task queued behind a worker that's held, by a task's poll or by the machine
stalling it, waits at most for that hold, unless another worker finds it first: Tokio wakes another
worker for queued work only through workers that come back to their queues. So no task's poll may
hold its worker, and work that grows with the build goes to the pools.

Every task poll on the build's runtime is timed, whatever spawned the task. A poll that holds its
worker past the scheduling bound is a held wait line in the trace naming where the task was spawned,
unless the worker's readings either side of it show it waited long enough for a CPU to bring it
under. The poll hooks read the kernel's counters only after a poll already past the bound, and take
the reading before it from the latest one the worker took, so a poll costs no read. The benchmark
harness fails the measured build for a held poll as it does for a late step, and names one its
readings can't tell from a wait for a CPU as unsure.

Each worker keeps the poll it has under way in a cell of its own, which any thread can read. A poll
that began while the trace was the runtime's is the trace's until the trace ends, whoever let the
runtime go first. The poll's own hook records it, or the trace's end does, whichever takes it from
the cell. A poll under the bound writes its own worker's cell and nothing any other worker writes.

A trace's end first stops new polls from being its own, then waits for those under way, for the
scheduling bound at most. One still under way then has held its worker past the bound, so the end
records it up to there, and a poll that never ends keeps no build waiting. The wait runs on the
thread that finishes the trace, in a build one of the data-parallel pool's. A trace finished on one
of the runtime's own workers waits for nothing, so a poll that passes the bound only afterwards is
missing from it.

The kernel counts a thread's wait for a CPU once the wait is over. A worker that's runnable and off
its CPU as the trace ends may have a wait no counter holds yet, and nothing tells that wait from an
earlier sleep. Its line says the most the wait can be. A poll past the bound even with all of that
off is held like any other. One it could bring under fails no build, and the harness names it and
counts it apart.

The `shikumi` binary allocates through mimalloc, which takes its memory with `mmap` and never from
the program break. glibc's malloc serves a thread from its main arena when it has no other arena for
it, and the main arena grows the break with `brk`. A test in the gate allocates 256 MiB, in blocks
glibc's main arena would take from the break, with glibc told to keep that one arena for every
thread, and finds the break where it was.

Every step in the build's trace records what released it, from that closed set. So a wait nobody
wrote down shows as a step that started later than its reasons allow by more than the scheduling
bound, 5 ms (`SCHEDULING_BOUND_NS` in the trace crate), once the time the worker that started it
spent waiting for a CPU across that stretch is taken off, since that wait is the machine's, not the
build's. That wait runs from the worker's last reading of its counters by the time the stretch
began, at a step, a queue or a park, to the step's start. A stretch with no reading at either end is
judged whole.

The benchmark harness fails a measured build for such a step. An engine test in the gate plants one,
holding every worker from its next unpark while a step could start, and finds it named; another
holds one worker inside a task's poll while a fan of steps is ready, and finds none late, which on
one worker every step would be. A wait inside a step, such as a hold waiting for a pooled
connection, is that step's cost.

## What a worker never frees

Nothing a build is done reading is freed on a worker. What the walk made of each unit and the plan's
graph go back to the build's caller, and however the caller lets go of them, the data-parallel pool
frees them. `shikumi build`, which exits once it has reported, leaves them to the process's end.

What's left of each run's warm directory once the build has handed its keep to the worktree's owner,
which grows with the unit's session, the pool frees beside the hand-over. The build gives back its
leftovers once that's done, since a leftover still placed goes to them as it's dropped. Neither
touches what the hand-over reads, so both run beside it, and both have ended before the build is
taken apart, so every one is gone while the build lives.

What a build's rooting names grows with its outputs and what the worktree held, so it's worked out
on the data-parallel pool, never on a worker. It asks the store nothing, so the trace counts it as
the build's `results` work: only a generation written through the store is a `rooting` step.

## Open descriptors

A build holds open more descriptors the larger its workspace: several thousand for the largest
workspace Shikumi is designed for, past the soft limit of 1024 a login session or a service is
usually given. So `shikumi build` raises its soft limit on open descriptors to its hard limit as it
starts, and `shikumi ingest` does the same, since an owner holds open what a build handed it beside
its own work.

Every program the build starts that doesn't set its own limit, the slot's processes' programs among
them, gets back the soft limit the build was started with, so a tool sees what it would under Cargo.
`shikumi ingest` sets its own, so the owner and the remover are started without it. The build passes
them the limit it was started with in their environment, so the programs the owner starts get back
the session's limit rather than the build's raised one.

`shikumi-descriptors` in `crates/descriptors/` makes every command the process starts and holds the
list of programs that set their own limit. The gate's spawn check refuses a command made anywhere
else, so none can miss it.

Giving a limit back takes a hook between fork and exec, so std forks the build to start such a
program rather than spawning it; the build's own programs start while it plans, at its smallest. The
owner needs a hook of its own, to start its session and keep the descriptors the build hands it, so
it's forked at the build's end whatever its limit. [The descriptor table
record](../records/descriptor-table.md) has what each start costs.

A limit that can't be raised, under a hard limit of 1024 or a container that refuses it, leaves the
build at the limit it started with. A build that then runs out fails saying the limit, the hard
limit and how to raise it.

### The descriptor table

With the limit raised, `shikumi build` grows its process's descriptor table once, before anything
starts a thread. The data-parallel pool starts its threads as soon as its size is set, so the growth
comes first, then the pool, then the async runtime.

Linux grows a table that threads share only after an RCU grace period, and every other thread
opening a descriptor waits for that growth. So a table that grows under load stalls every worker
that opens a descriptor for a grace period, and the tasks it drives with it. A table grown while the
process is alone waits for none, and the kernel never shrinks it.

Its size is one bound, not a model of the build. What a build holds open grows with its workspace's
crates and its slots, and the bound is several times what the largest workspace Shikumi is designed
for holds open, at a cost of about half a MiB of kernel memory. [The descriptor table
record](../records/descriptor-table.md) has the counts. The soft limit caps it.

## The critical path

The same releases give a build's critical path: from the step that ended last, back through whatever
released each step last. The tools' own runs along it, inside each compile or link step from the
tool's start to its exit, are the floor a build's wall time is held to, since nothing Shikumi does
around them makes them shorter: the compiler's and the linker's, and a build script's, whose run
Cargo pays as well. The rest of each such step is the program's own work around its tool. The rest
of the path is what Shikumi adds, each stretch a step, a full resource or a wait no trace says, and
the benchmark harness names it.

A step queued for its resources in the order it asked for them, as a unit asks for admission and,
once admitted, for its place for unit work. Each of those waits runs from its own ask, or from the
grant before it if that came later, to its grant, so a resource is charged only for the time the
step waited on it. Time after what released the step and before it asked for anything is in no
queue, and the path counts it as unasked.

### A wait counts as its holders' work

A wait on the path for a full resource counts as what the resource's holders were doing over it.
Each unit's line records every resource it held, from grant to release:

- its build slot, room for unit work and admission, as their permits are given back;
- a jobserver token or a thread of the data-parallel pool, for as long as it ran on one;
- the build's quiet, for as long as its task ran, since the quiet waits for every unit to be done.

The build's own steps that still run then hold the quiet too. A queue's `held-by` is a hold as well:
the step it names held the resource over the times it gives, doing that step's work. So a batch's
wait for the state database's write lock counts as the writes of the batches before it. A hold
several queues name counts once.

Each instant of the wait is shared evenly among the holders at that instant, and each share goes to
what its holder was doing: its tool running, its program around the tool, its sandbox's setup,
Shikumi's file work, the daemon's work, Shikumi's work in memory, or nothing. A thread of the
data-parallel pool records which it is. So a wait for one also counts the pool handing out work: on
a thread, from a group's submit to its first item there, between its items, and until the waiting
item starts on it.

An instant no recorded hold covers stays a wait for the resource, so the parts of each wait sum to
it and the path still sums to the build's wall time. A step that starts within the scheduling bound
of what released it waited for the runtime to get to it, which the path counts as the runtime
between steps; one that starts later waited for something no trace says. Where the benchmark harness
timed them, the time after the last step is the command writing its own trace, which it does before
it returns, then its report, up to its last output, then its teardown and exit.

## Fused pairs

A backend can pair a metadata unit with its codegen unit when the codegen unit's program writes,
part way through, exactly what the metadata unit's would. The owned sandbox then runs the pair as
one process. The metadata unit is done once the program says its file is written, which is copied
out while the process goes on, and its dependents start then. The release is timed when the sandbox
read that line, which is before it saw the program end, however late the engine gets to it.

The engine checks every pair once, with the plan: a codegen unit may read only what its metadata
unit reads, never its metadata unit's own output. The pair's two tasks start together and settle
which runs. When both have to, the codegen unit's task runs the process and holds its one build slot
until the process exits, so dropping the build stops the process whichever unit is done.

A pair is reused only whole, so under the owned sandbox the two either both reuse or run as the
one process, a run again on disk after a failure in memory included, and the trace says for every
unit whether it ran fused. One derivation per unit always runs the two apart, each from an empty
session, and an asserted metadata output is confirmed on its own bytes.

## One jobserver

The owned sandbox's programs and their threads share one pool of tokens, a token per core, as Cargo
and its rustc processes share theirs. Each program takes a token before it starts, and rustc takes
one for each codegen thread beyond its own.

A program whose backend says it takes its tool's token itself, as the Rust builder does, starts
without one. It takes one from the pool just before rustc, a build script or any program it runs
starts, and gives it back when that exits, as a make job does for each child. So the slot's setup
and the builder's own work around its tool hold a build slot but no core.

The pool is a named FIFO, GNU make's `fifo:` jobserver, bound into every run and named in
`CARGO_MAKEFLAGS`. It's the engine's: builds and confirmations running on it at once share one pool,
which goes once none of them holds it. So a token a killed program took with it is lost only to the
work that ran beside that program.

### A daemon's share of the cores

A daemon's builder isn't given the pool, and the Rust builder makes one from `NIX_BUILD_CORES` there
instead. The engine tells a daemon on this machine what that says with each build: the machine's
cores split over the engine's slots as the owned sandbox splits them, and at least one. It's told
through the worker protocol's `SetOptions` or the CLI's `--cores`. The daemon puts it in the
builder's environment and never in the derivation, so nothing machine-specific reaches a
derivation's hash.

A confirmation takes a build slot as a unit does and, on an engine with the owned sandbox, a token
for each core its derivation is told. So whatever one engine runs side by side stays within the
machine's cores, whichever executor runs it. A daemon left at `cores = 0`, which hands every build
the whole machine, sees the same bound. More slots than cores are the one way past it: each unit is
still told one core.

`SetOptions` sets every field it carries, such as `max-silent-time` and `substitute`, with nothing
that keeps the daemon's own value. So its other fields are what the client's Nix configuration says,
read through the host's `nix` as Nix's own client sends them. They're read the first time a
derivation build on this machine needs them, beside that build's `.drv` being added. A daemon whose
own settings differ from the client's gets the client's for Shikumi's derivation builds, as it does
for `nix build`.

A daemon reached over `ssh-ng` builds on its own machine, whose cores this machine's count says
nothing about, so its builds are told nothing, and its own `cores` and every other setting decide.

## Why the owned sandbox

The choice rests on the overhead fixture's numbers.

| Executor | Per unit | Per graph level |
| --- | --- | --- |
| the owned sandbox | 0.64 to 0.90 ms | 1.2 to 1.8 ms |
| one derivation per unit | | 33 to 75 ms |

The rest of the gap on an edit to a crate many others depend on is pipelining, which fused pairs
give: a crate's dependents start on its metadata while its codegen runs.
