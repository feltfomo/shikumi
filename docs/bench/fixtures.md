# Fixtures and records

The benchmark harness measures on fixtures that come out the same every time, against a Cargo
baseline run the same way, and writes one record per measured build in a published schema. Comparing
a candidate with the baseline is then a join on the record's fields.

## A seeded Cargo workspace generator

Crate count, depth, dependencies per crate, modules, functions and the share of generic functions
are tunable, with an optional large crate. A seed gives the same bytes on every release, and
generating prints the fixture's digest.

## A checkout fixture

A checkout fixture is a commit of a real repository, built as a developer's checkout of it is. Its
directory holds the repository and, for each edit, the file it rewrites and that file's whole
contents after it. The edits apply in the scenarios' order, so two edits to one file stack.

It can't be regenerated, so a record names what it measured:

- the commit, and a digest of the tree it built;
- for each edit, the file, a digest of its contents and how many packages it rebuilds, which come
  from Cargo's own unit graph for the selection's command.

A round builds the commit afresh with a salt of its own: an unnamed const and a `#[used]` static of
the crate's own test build. Every package's library and binary roots end with it, where its manifest
puts them, or otherwise where Cargo finds them: `src/lib.rs`, `src/main.rs` and `src/bin/`. So its
sources and every output built from them, binaries included, are new to the store, while every
binary links what it would unsalted.

A workspace member the salt doesn't reach is refused. Both candidates resolve registry crates
offline from a Cargo home given with the checkout.

Every bar of a job takes the same salts, since each starts its Shikumi builds' salts from the same
base, so two bars on one workload add the same paths. That's harmless only because every bar frees
what it added before the next bar starts; a delete put off past a bar meets it first.

## An overhead fixture

The overhead fixture is a graph of units whose builders do nothing but write their output, so a
measurement of it is the floor cost an executor adds per unit. The graph names its shape and how its
outputs are made.

| Shape | Measures |
| --- | --- |
| wide | throughput |
| a chain | latency |
| fan-in, each unit taking the units 1, 2, 4, 8 and so on before it, so reaching every earlier one | a unit's cost against its reach |

Its outputs are empty or a given size, such as a library's or a linked test's. A sized output is the
unit's own static program copied end to end and cut there. So what an executor hashes, scans and
adds is a binary's bytes, with the one reference to an input that the program's own path gives.

With `--lines` each unit prints that many short lines and writes an empty output, for what carrying
a builder's log costs.

The engine runs inside the bench for these builds. So each record names the program that ran by its
digest, and gives that program's own CPU time over the build, which the daemon's other work doesn't
move.

## The Cargo baseline

Plain Cargo builds a generated workspace in place, each build reusing the session the previous one
left, through six scenarios:

1. cold;
2. no-op;
3. a private function edit;
4. a public signature edit;
5. a public function added to the hub, which changes its interface and nothing it already
   instantiates;
6. an edit to a file in the hub's crate directory that rustc never reads, whose rebuilt output is
   byte-identical.

It runs with incremental compilation on and off. It builds the target selection it's given with the
Cargo command `shikumi build` plans that selection from.

## The result record

The result record is one JSON line per measured build, in a published schema at version 18.8.

### What a row names

Each record names the commit that measured it and which run of its campaign it came from. A
candidate with build slots names how many, and one without them is refused. A Rust build names its
target selection, and rows compare only within one.

### CPU

A record carries its wall time and the job's CPU time, the job's own cgroup's and the daemon's
together, so a build is charged for its work wherever it ran. Beside it are Cargo's process tree and
the whole machine's CPU over the same window, so the load it ran under shows.

The daemon's cgroup is charged whole, so the figure is the build's alone only while nothing else
uses the daemon; `cores record` gives each daemon connection a row of its own. A counter that went
backwards over the window is refused. The job's figure is null where the cgroups can't be read, and
the bar refuses to measure without it. The daemon's cgroup is given with `--daemon-cgroup`.

### Memory and the machine

A record carries the most memory the bench's cgroup held at once over the build, from its
`memory.peak`. It also carries the machine around the build: its available and free memory and free
swap as it started, the least memory available while it ran, read every 100 ms since the kernel
keeps no low mark of it across the machine, and the pages it swapped and the time its tasks stalled
on memory and on I/O over it.

### The outcome

A record carries a bucket per kind of step the build paid for, and the outcome its scenario claims:

- units built and skipped against the fixture's model, and bytes sent;
- what its outputs are held to;
- every step of its trace that started later than its recorded reasons allow;
- which version that trace was, since the bench reads its own trace version and the older ones whose
  lines it still reads.

The bench reads its own older record versions too, and a verdict over one says which version it read
and what that version charged a critical path's waits to.

An executor's outputs equal a reference built from an empty start, unless a seeded run made one of
them, in the build or in an earlier one it kept it from. The record says so rather than compare,
since a seeded output differs from an empty start's by design. Cargo's have no reference.

Some derivations give other bytes on every build, such as a build script that writes the clock. The
bench nominates each derivation both builds ran with different outputs to Shikumi's own build-twice
check, against both builds' state databases, once the timed builds are done. The marks come from
those records, and the two have to agree, or the row is refused.

The comparison then leaves out each marked derivation and the derivations only one side ran because
a marked input gave them other bytes. It holds every other action, and the record says how many it
compared out of how many. A nominated derivation the check finds reproducible stays in the
comparison, and fails it.

A row whose units compile incrementally says what they started from: how many were seeded, how many
of its outputs a seeded run made, the work products their sessions hold and how many of those rustc
reused.

### The short-memory row

A short-memory row's Shikumi record names its memory filesystem:

- its size, the edited sessions it was sized from and the reserve, and a tenth more. The sessions
  are those of the round's public-signature edit, as the bench measured them;
- the filler the bench planted before the timed build, so the reserve fails as something else
  holding memory makes it fail;
- what it had free as the build started, which has to be under the reserve.

Beside them are the worktree's sessions as a command in the row's namespace read them as the build
returned and once its owner was done. That's the link to them, the memory root's record of them, and
their blocks counted at each path and at each file once.

A Shikumi row that untimed builds came before says whether an owner of its worktree was at work as
it started, as the worktree's running lock said.

### The model of an edit

Every candidate's model of an edit is the same: a crate rebuilds when a file rustc read for it
changed or a crate it depends on rebuilt, never for a file rustc didn't read. A build that finds
every unit by its reads, a no-op or one after an edit to a file no unit read, pays only its action
index, its plan, a scan of the sources and its derivations, since it may need no daemon at all.

A Rust workspace's unit is a crate, built when any of its units ran. The backend's compiles and
links, or its derivations, number at least the crates built.

### Validation and scenarios

A checkout validates only against its repository, which `validate --checkout <label>=<dir>` names.
Scenarios cover the Rust fixtures, the overhead fixture's per-unit overhead, latency floor and cost
against reach, substitution, garbage collection and path registration.

## Self-checking records

A record doesn't parse unless its buckets cover every step its mechanism pays in its scenario,
inside its timer, and its outcome matches the fixture's model. `validate` also regenerates each
fixture from its seed and parameters and refuses a digest that doesn't match.

## What a run measures

`--checkout` names the checkout a bar, a cold run or a comparison measures. The bench builds its
flake's `shikumi` package and whichever of its Rust toolchain packages `--toolchain` names, and
refuses a `--shikumi` or `--toolchain` that isn't one of them, naming what the checkout builds. It
writes them, the toolchain's builder and the digest of the checkout's diff into every record and
count.
