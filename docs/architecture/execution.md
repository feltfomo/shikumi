# The core and execution

The core is one process per command that runs a build's units through two executors behind one
action record. A build hands what the owned sandbox made to Shikumi's cache once its units are done,
and leaves keeping sessions, writing the generation and landing the cache to the worktree's ingest
owner, so nothing on a command's wall path waits on store work that grows with what it made.

What it gives you: [execution](../capabilities/execution.md).

## The core

One process per command. One Tokio runtime per process. CPU work such as hashing and scanning runs
on the data-parallel pool or the blocking pool and never on the runtime's workers.
`shikumi-parallel`, in `crates/parallel/`, owns both pools: every job either runs is started through
it, which records the call that started the job for the trace's wake lines. It owns every thread a
process starts outside the pools, each named, counted and joined by its owner, and every program a
process starts from async code, which it spawns on the blocking pool rather than on a worker.

It also builds a build's runtime: a worker for each core the build is given, counted at run time
with affinity and cgroup limits, and a blocking pool that starts as many threads before the build
begins. The workers steal ready tasks from each other, but a task queued behind a worker that's held
waits for that hold unless another worker finds it first, so no task may hold its worker. The pool
keeps every thread it starts for the runtime's life, so a job started during the build finds a
thread waiting and no worker stops to start one. The build's own future runs as a task on the
workers, never on the thread that started the runtime.

A job that finds no thread idle makes one, and Tokio makes it holding the lock every job's start
takes, so every other start waits out the thread's making. So in the build's run set-up, before any
unit is issued, the engine starts the pool ahead for the most jobs its units can have in flight at
once, which its own queues bound whatever the plan's size. A slow start of those threads is then
run set-up's time in the trace, not a unit's lateness.

An admitted unit and a unit holding a place for unit work each start one job at a time, and a unit
holding a slot two: its run's beside its output's hand-over. The threads are made from a pool
thread, never a worker. The trace's build line says the pool's threads as the units began and as
they ended, and the two are equal when no unit's job made one.

Every task belongs to the command that started it and is cancelled with it; Ctrl-C stops outstanding
builds through the transport before the process exits. A batch of jobs, `shikumi_parallel::batch`,
owns its jobs the same way: dropping it aborts them, a blocking one only if it hasn't started.
Building and walking a batch's order is linear in its jobs plus the waits between them.

**Current:** the engine, `shikumi-engine` in `crates/engine/`, owns a build's concurrency and
cancellation. One set of build slots bounds how many units' processes run at once, whichever
executor runs them; the daemon's `max-jobs` is counted per connection, so it never does. Each unit
is a task in one set owned by the build, so dropping the build's future aborts every unit. A
sandboxed program dies with its whole process tree, and the transport's connections close, which
makes the daemon stop their builds and drop their temporary roots. `interruptible` drops the build
on Ctrl-C.

## Executors

Two executors run the same action records, and a backend never knows which executor ran an action.
An action is a unit's program with its arguments and environment, its declared inputs as store
paths, the output family its flags put it in, and whether it compiles or links. It writes one
output, `out`. It defines its own derivation, and that derivation's path is the action's identity,
which the action index keys on.

| Executor | Runs | Its outputs |
| --- | --- | --- |
| The owned sandbox | the developer's edit loop | asserted |
| One derivation per unit, over the daemon socket | confirmation of asserted outputs, CI, the push path, remote builders | built here, where the build says it ran in a sandbox |

- **The owned sandbox.** Shikumi runs the program itself in an unprivileged namespace sandbox, keeps
  the output in its own cache, as [the cache](cache.md) says, and seeds a unit's warm state there,
  as [Rust below the crate](rust-incremental.md) describes. What it isolates and how is on [its own
  page](sandbox.md).
- **One derivation per unit** is the sandboxed build that makes an output built, and the only kind a
  shared cache or a remote builder sees. Its output is [built
  here](provenance.md#what-a-build-says-of-itself) unless its build couldn't vouch for itself or one
  of its inputs is asserted. Batched derivations aren't built.
- **Transport.** Both go through the worker protocol over the local daemon's socket by default. The
  CLI is the conformance oracle. The owned sandbox binds its inputs from this machine's store, so it
  runs against a local daemon only.

**Current:** the owners are these.

| Crate | Owns |
| --- | --- |
| `shikumi-action`, in `crates/action/` | the action record |
| `shikumi-sandbox`, in `crates/sandbox/` | the sandbox |
| `shikumi-tree`, in `crates/tree/` | the walk every tree removal and copy-out takes |
| `shikumi-descriptors`, in `crates/descriptors/` | the process's descriptor limit and table |
| `shikumi-cache`, in `crates/cache/` | [Shikumi's cache](cache.md) |
| `shikumi-engine`, in `crates/engine/` | the scheduler, both executors, confirmation, the hand-over and the ingest owner |

## Where outputs go while units run

An owned unit's output stays where its run wrote it, and its dependents bind it from there. Nothing
is added to the store or recorded in the state database while units run. A gatherer beside the
schedule takes each output as its unit sends it, with what it will record of it, and holds it until
every unit is done.

The one exception is a unit built as a derivation, whose daemon reads its inputs from the store. The
gatherer publishes those first, with what they refer to, when it asks: from their run directories,
from the copies [Shikumi's cache](cache.md) holds, from the build's downloads, or from the plan's
kept inputs, in one hold and one add, each path after those it refers to. The unit waits for that
add.

A build of derivations can find an output in the cache, where an owned build left it. If a unit that
runs reads it, the build publishes it too. What the walk finds goes before the first unit starts,
and what a unit finds later goes in a gap.

An output is hashed and scanned for references as it streams from its run directory through a
buffer, so no output is ever whole in memory. A node is staged the same way, and recorded nowhere,
since no action made it.

Each build's run directories are in one directory of the build's own, and a dependent binds an
output from its run directory, under a lease its run holds until its process exits. A build that
fails or is dropped removes what's left of its directories once it's done.

## The trace's spans

Every build can record a [trace](contracts.md#the-build-trace) of where its time went. An owned
unit's line in it holds the parts its setup took, from the engine's own steps through the sandbox's
either side of the process's start. It also holds the parts its program's own work around its tool
took, as the program stamped them, each inside the unit's setup and compile spans.

The engine's own end, taking the build apart before its tidy and rooting, is a span of the build's.
So is a Rust build's own work after the engine returns: giving its outputs their stable names in the
cache, writing the project model, naming the caller's variables, installing the executables, and
working out what it hands back.

## The hand-over

Once its units are done, a build that ran units in the owned sandbox hands what they made to
Shikumi's cache, whether or not it roots in a worktree. One type, `HandOver` in `shikumi-cache`,
holds the order. It leases the directory the build hands its runs to in the cache's front tier, and
each run directory that staged an output moves there by one rename. Then it writes, in one
transaction, each output's row in the cache with the stats of its copy as its run left it, its
provenance record with the cache as its home, its action index entry and what its run read. The rows
of what the build downloaded go in the same transaction.

So a row never names a copy that isn't there: a crash before the transaction leaves bytes no row
names, which the cache's sweep removes once the lease is gone.

A path whose row an earlier build left, with the same hash and a copy that still holds its stats,
keeps that row. So two builds that make one output leave one copy, and each is given the copy that
stays. The earlier copies are statted before the transaction, which keeps such a row only if it's
still the one that was statted.

A run that failed or gave bytes another run staged first isn't handed over; the build's directory,
with whatever is left in it, is set aside for its engine's remover. The hand-over is one rename per
run and one commit, whatever the outputs weigh.

## The generation

A build that roots in a worktree works out its generation as [roots and state](roots-and-state.md)
says. The store part is the paths of its set whose home is the store. When that is what the
generations that stay already root, the generation is files alone, a link and its local list: the
trace's `rooting-files` step. Otherwise the write adds a manifest and registers the root, which are
daemon requests: a `rooting` step.

A build that handed its owner runs' keeps leaves the write to the owner, which it starts anyway, so
the write is off the build's path. Otherwise the build writes a files-alone generation itself, and
leaves one that asks the store to the owner, or makes it itself where no owner runs. Either writer's
step says which the write was. The build starts an owner whenever it handed the cache anything, its
runs left sessions to keep, an output it used is still waiting in the front tier, or a generation
named for an owner is still unwritten.

The build names its set for the owner under `ingest.lock` beside the generations, the lock that
keeps one writer of a worktree's generations at a time; a wait for it is a queue for the `ingest`
resource. A build that writes its own generation takes the same lock, and an earlier build's named
set is older than that write, so it's forgotten. Then the build hands over and returns.

## The ingest owner

### Across the exec

The build starts the owner as `shikumi ingest` in a session of its own, so the terminal's Ctrl-C
doesn't reach it, and returns without waiting for it. It hands the owner everything it holds for it:

- the worktree's running lock, as its stdin;
- each run's key's lock;
- a duplicate of each of the build's hold's daemon connections, each at a descriptor its arguments
  name;
- the runs' keeps, written to an in-memory file the owner also inherits, since thousands of them,
  each naming two paths, outgrow the length a command line may have.

A daemon keeps a connection's temporary roots for as long as any process has the connection open. So
the store-homed outputs the build reused stay held from before the build lets go until the owner has
held them itself and rooted the generation that names them.

That rests on two things. Each connection is served by a daemon process of its own, whose temporary
roots go when the connection ends: CppNix 2.35.3 and Determinate Nix 3.24.2 fork one per connection
in `src/nix/unix/daemon.cc`, and Lix 2.95.4 and 2.96.0 start a subdaemon per connection in
`lix/nix/daemon.cc`. And a connection ends only when the last descriptor of its socket closes, in
whichever process.

So the build closes its descriptors without shutting the socket down, since a shutdown acts on the
socket and would end the owner's connection too. The transport's tests hold the second; the
conformance runs check a collection right after a build's return against each implementation, on
NixOS, and elsewhere it's unverified.

### The owner's work

The owner first keeps the sessions of the runs the build handed it, each in its key's slot as a
build's keep does, its record taken as it's kept, so it's every worktree's to seed from at once. It
keeps them all as it starts and beside whatever compiles, letting each key's lock go as its slot is
kept.

Then it writes the named set's generation. With the worktree's ingest lock let go, it removes what
the worktree's builds set aside, which is all an owner started with `--set-aside-only` does. Its
last work is [the memory root's upkeep](memory-root.md), which lands what the front tier holds in
the disk tier, and the cache's eviction.

A run of the next build that wants a key whose keep the owner hasn't made yet, in the owner's first
moments, finds its lock held and seeds as a run whose key another run holds does. Every owner holds
`running.lock` beside the generations shared until it has written down what it did. `shikumi ingest
--wait` takes it whole first, so a wait returns only once each owner's trace is complete. Spawned
owners append what they say to `ingest.log` beside the generations, started again past 1 MiB.

### Where no owner can run

A build that can't start the owner, or can't hand it its hold, does the owner's work itself before
returning, its keeps among it: the same promise, kept slower, not a second path. That's the case
over `ssh-ng`, whose connections are an ssh process's pipes and can't be handed on. One whose owner
couldn't start says why, since the person sees a build that took longer.

### After the owner is killed

An owner killed before it keeps a run leaves the key's slot as a killed run's keep does. The next
run of the key finds a session no keep recorded and sets it aside, so it costs that run its seed,
never a session nobody checked. A named set it didn't write stays named for the next writer.

## Executables

A build places each executable at a stable path, `.shikumi/bin/<package>/` in the worktree, by a
link to its output's stable name in the cache. The link is made beside it and renamed over what was
there, so a program still running from there keeps the file it started from.

Where the memory filesystem forbids execution, the memory root's mount flag says so, and an
executable whose copy is in the front tier is placed by a copy instead, which the build says by
name.

The flag is read once for each cache tier, not once an executable. The stable names and the front
tier's sides are known once the build is placed, so they're read beside the build, and the install
at its end waits on no filesystem for them. A front copy outside both sides is a tier of its own,
and only such a tier is read at the end.

A copy keeps a record beside it of the stable name it came from and how the place statted once
copied. A stable name is its output's content address, so a place that still stats so holds that
output.

An executable that runs another, as an integration test runs its package's binary, names that
binary by its store path, which an owned build doesn't make: the binary's output is homed in the
cache. So whatever runs a test first calls the engine's `ready_to_run`, which publishes each binary
the test names in the store from its cached copy, through the untrusted content-addressed add
publishing uses, and leaves one the store already holds as it is. That's the test run's cost, once
per binary's bytes, never the build's.

It places only what the place doesn't already name, by its link or by that record, and removes
nothing else, so a package's executables an earlier build placed stay. The links and copies go side
by side on the blocking pool, as many at once as the build's limit on its cores allows. One that
can't be placed is reported at its stable name with a warning; it fails nothing.

## The project model

`rust-project.json` names each output it lists, a package's root, a build script's `OUT_DIR` and a
proc macro's dylib, by its stable name in the cache, so writing it waits for nothing the owner does.
A name stays the same while its copy moves between tiers, so the model never has to be written again
for that. An editor loads a proc macro's dylib as code, so where its copy is on a filesystem that
runs no programs, the model names a copy of the dylib under `.shikumi/proc-macros/` in the worktree
instead, which the build says by name.

## What the trace names of the hand-over

A build's line names the outputs it handed the cache, in `handed`, the ones earlier builds handed
over that it found still waiting to be landed, in `waiting`, the store paths its walk's hold named,
in `held`, and the store part of a generation it wrote, in `rooted`. So a reader can check
that none of them is an output whose home is the cache.

An owner a build started writes its own trace beside the build's, with `.ingest` appended to its
name. Its line names the store part of the generation it wrote, in `rooted`. It counts what the
sessions it kept for the build reused and, in `copied`, the output bytes it copied to the disk tier,
which an output it moved there adds nothing to.
Each keep is a span of its run's unit, and each part of its upkeep a span of its own. The build's
line counts only the sessions it kept itself, so the build reused the sum of the two.

`shikumi ingest --wait` returns once the worktree's owners are done, doing the owner's work if none
is at it, and writes its trace with `.wait` appended. The benchmark harness waits on it outside a
build's timer, recording the wait beside the row, and adds the owner's count to the build's.
`OwnerTrace` in `shikumi-rust` names both.

## One rule

Nothing on a command's wall path waits on store work whose size grows with what the build made. An
output the owned sandbox made is found, bound, placed and kept live through Shikumi's own records,
its toolchain is held open rather than asked about, and its downloads are Shikumi's own. So a build
there opens no connection to the daemon before it returns, but for one add: a source a placed
program names that the store lacks. What the store has to hold beyond that, a placed program's
references and the root that keeps them, is the owner's to add.

The derivation executor asks the daemon about everything its units read and give.

File work of Shikumi's own beside a compiler is what a unit's start and its output's return need:

- making its run directory;
- binding its session at `/build/incremental`, and its inputs;
- emptying the slot's view of the last run's mountpoints;
- reclaiming the output, copying out a released metadata file, addressing it and staging it.

The hand-over, the state database's records and the warm finish all come once every unit is done.
The owner's keep of each run is made as soon as the owner starts, beside whatever compiles. A key
still held when the next build seeds sends that build's run to a directory of its own, seeded slowly
and kept at that build's end, while a keep only removes the slot's seed record and records the stats
of the slot's files.

Any filesystem's locks slow a compiler that shares them with a writer, as btrfs's tree locks and
rename mutex were measured slowing rustc. So the owner's copies to the disk tier run in the upkeep
lane, only while none of the user's builds does.

### What runs beside a compiler

While any of a build's own compilers runs, the build writes nothing to the store, the cache or the
state database. Its writes come after its last compiler, or in a gap: a moment when none of its
compilers runs. The engine's `gaps` module owns that. A unit enters it before its program starts,
and a write that needs a gap waits there and holds the next compiler back until it's done.

What a unit has to have before it can run, and what it leaves, wait like this:

- a download of one file goes to memory where it fits, and any other to disk in a gap;
- what a build reads of the cache is covered by one line in its lease, written before its first
  unit;
- an output's row, a download's, a last use, source reads and a forgotten row go in the hand-over's
  commit;
- what a unit built as a derivation reads that only the cache or an owned build has goes to the
  store in a gap.

The derivation executor can't wait, since the daemon reads what a unit needs from the store. There,
and for a unit an owned build has built as a derivation, these run beside other units' compilers:

- a unit's `.drv` add;
- the daemon's build of a fetch, with its `.drv` add;
- re-addressing a unit's output, and the record of the re-addressed copy;
- a written node's add;
- the rows of the record of store paths, each before the add it's for;
- what a unit's output is worth.

`Excepted`, in the `gaps` module, is the one list of those. A test holds this page to it, and
another holds a compiler open while a build has every kind of write to make, and fails on any write
the list doesn't name.

## A build asked to stop

The first Ctrl-C asks a build to stop: its compilers are killed at once. Then, with nothing
compiling, it saves what it had finished, handing its outputs to the cache and keeping the sessions
they left, before it says it was interrupted. It writes no generation, since it didn't finish its
plan; the next build finds what it saved through the action index and reuses it.

A second Ctrl-C ends the build without saving: its processes are killed and its connections closed,
as cancellation always ends what a build owns. A build killed outright, or by a power loss, loses
that build's unsaved work and nothing else. A row is written only after its copy is in the front
tier, so none is left without its bytes, and the next build runs the lost units again.

## References and closures

Each path's references are asked of the store once, by whichever unit needs them first, and kept,
each path named by a dense id. An input path's closure is kept too, once a unit has made it, so a
unit's closure is the union of its inputs' kept closures. The union is made without the table's
lock, and when one input's closure covers the rest it's that closure itself, shared. A recorded path
naming different references clears the kept closures, which are made again on next use.

## An engine's directory

Each engine's builds' directories, slot views and jobservers are in a directory of its own in the
work directory, named for that engine alone, since a pid is reused and repeats across PID
namespaces. A lock beside it is held while anything of the engine's may write there. The directory
and its lock go when the engine ends, and the next engine to start removes those of every engine
whose lock it can take, one that was killed among them.

A run that keeps no session works in a directory of its own in its engine's directory: one whose key
another run holds, and every run of a build without a sessions directory.
The run removes that directory once it's done with it, and whatever a killed run leaves goes with
its engine's directory. A session a run keeps never passes through here: it works in its key's slot
in the worktree's sessions directory, as [Rust below the crate](rust-incremental.md) says.
