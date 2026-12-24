# The bar

`shikumi-bench bar` takes `shikumi build` and Cargo with incremental on through every Rust scenario
in the same rounds, and `shikumi-bench verdict` judges the records it wrote. Rows are judged on
pairs built one after the other in each round, so load that slows a round slows both candidates.

## Rounds

`bar rust-workspace` generates each round's workspace from the run's seed plus the round, and `bar
checkout --fixture <dir>` builds a checkout fixture's commit salted with the run's salt plus the
round.

`--second-checkout`, with its own `--second-shikumi` and `--second-toolchain`, times a second
Shikumi build in the same rounds, so two builds of Shikumi are compared under the same load. It's
refused as the first is when its checkout doesn't build it. `--second-place` without it times the
first's own build placed elsewhere, as [placed directories](#placed-directories-a-diagnostic) says.

Either way a round is a committed Git repository for each candidate, which it builds in place, each
edit stacked on the last as the baseline stacks them. Each Shikumi build has a state of its own, and
one more for the reference builds its rows are held to.

A cold row compares cold builds, not cold networks, so both sides start it from the same downloads,
with nothing extracted. A checkout's Cargo home holds every crate its lock names as Cargo downloaded
it, and Cargo builds offline. Before each side's cold row, outside its timer, the bar removes what
Cargo extracted into the home. Before one of Shikumi's it also puts each downloaded `.crate` in the
row's own cache, and in the store where the store lacks it, for a build of derivations, both under
the path Shikumi's download of it names.

Cargo then extracts what it reads, as Shikumi unpacks its own. A Shikumi cold row whose trace still
shows a fetch is refused, naming the row.

Cargo runs under a stated environment. Of the environment the bench was started in it takes only
`PATH`, `HOME` and `TMPDIR`. Its Cargo home and its target directory are set by the row, and its
flags are the workspace's own config's, none from the environment or a config above the work
directory. Its `cargo` and its rustc, as `RUSTC`, are the ones the toolchain `--toolchain` names
links, so both sides build with one release, and for the per-unit comparison that rustc is the
timer. A variable of whoever started the bench never reaches a Cargo build, so it can't change the
build or show as a difference between the tools.

A Shikumi cold row also has to add its workspace's member sources, so its start is refused, before
the timer, when the store already holds any of them, naming each. The bar finds them by planning a
copy of the row's tree in a child of itself, given the row's Cargo home, and removes the copy after.
Planning writes its caches beside the workspace and touches no store, so the row itself stays cold.

### Reference builds

A round's reference builds run once its timed builds are done, side by side. Each builds a copy of
the state its row built, taken before an edit changed it. They share the cores between them, as many
at once as there are and each with its share of the slots, since a build opens a daemon connection
for each slot and a daemon's socket refuses past its limit.

A reference starts from nothing, so its derivations are what the timed build's plan made. The timed
build's state is held to it by those: each of their outputs has to be the reference's, and a
derivation the reference built that the state lacks refuses the row. A row the state keeps from an
earlier plan in the same copy, such as a lead build's, which the action index keeps until its output
goes, isn't the timed build's, and is left out.

Builds with the same toolchain give the same outputs for the same source. So each Shikumi build's
copy and its reference copy end every crate root with a static of their own, which no program reads
and which changes each output and nothing else of the work; Cargo's copy has none. A round whose
Shikumi builds recorded an output at the same store path is refused, naming the paths, since the
second would have built over the first's outputs.

### Turns and timing

The candidates take turns inside a scenario, the first turn moving on with each scenario and round
so each goes first as often as any other. No two measured builds overlap. The disk takes every write
before each timed build, outside its timer, so no build pays for the one before it.

### Back-to-back builds

After the edits, each candidate builds back to back twice for the leaf and twice for the hub. An
item the workspace never had goes into the edit's file, a private function for the leaf and a public
one for the hub, and a build follows. Another item goes in at once, and the timed build follows with
no pause, so its wall holds whatever it waits for of the first build's owner.

### Rows in copies of their own

Five rows then build copies of the round's fixture of their own, written before their builds. Each
has a state of its own and a salt past every copy before it. Each is held beside a control among the
bar's rows: the one-function edit, the no-op, the cold build and the public-signature edit.

| Row | Builds |
| --- | --- |
| a one-function edit | straight after the copy's cold build |
| a no-op | straight after the copy's cold build |
| edit beside the owner's copy | the third build of a cold build, an edit's build at once and another edit's at once, so it starts while the cold build's owner still copies |
| a second worktree | a cold build of a second Git worktree of the copy once the first's cold build and its owner are done; Cargo builds it as a cold build of its own copy |
| short memory | public-signature on a memory filesystem of the row's own |
| cold near the reserve | the copy's cold build, with the machine's memory held near the reserve; run only when `--row cold-near-reserve` names it |
| public-signature near the reserve | public-signature once the copy's cold build and its owner are done, with the machine's memory held near the reserve; run only when `--row public-signature-near-reserve` names it |

The short-memory row's filesystem is a user and mount namespace's, mounted over `/dev/shm`. It's
sized from what the sessions of the round's public-signature edit took, so the reserve holds as its
cold build starts and doesn't as the edit's does; the row refuses to time otherwise.

The row near the reserve holds a load of the bench's own across its Shikumi build's timer: one
memfd, so its pages are shared memory, as the memory root's are. Its bytes are written, not
fallocated: shmem's fallocate gives up with ENOMEM once reclaim tries to swap the pages it hasn't
finished making (Linux v7.3.1, mm/shmem.c, `shmem_fallocate` and `shmem_writeout`), which a load
this close to available memory meets whenever filling it needs swap. A written page swaps like any
other. It's sized from one reading of the machine's available memory, through the same source the
engine reads, less the engine's `near_reserve` line for the build's slots. A reading already at that
line refuses the row.

While the load is held, the bench reads the machine every 100 ms and gives it back at the first
reading under the reserve. The kernel frees a memfd's pages with its last descriptor, so a bench
that stops any way gives them back too. Its record's `load` says what it held, what it was sized
from, how it ended, and the eight programs holding the most memory as it was sized.

### What a row records

A Shikumi row records how long its worktree's owner was waited for after the build, outside its
timer. Every row carries the job's and the machine's CPU over its window. A round's records are
written only once the round is measured whole.

`--session-manifests <file>` appends a manifest of each Shikumi build's sessions after the cold
build and each edit of a timed round's sequence. Each is taken once the build's step and its owner
are done, so its reads are in no timer. [Reading a
job](readings.md#what-a-build-changed-of-its-sessions) says what `bar session-changes` makes of
them.

## The clean

Once a round's records are written, the round's trees go, and so does what its builds put in the
user's memory root. What they added to the store is gathered, listed as `round-<n>-added.txt` beside
the traces (or in the work directory without them), and, with every other round's, deleted in one
`nix store delete --skip-live` call as the bar ends, however it ends, outside every timer.

The sessions close first, since a path a session holds stays live until its connection closes. The
bar then checks that every gathered path is gone and fails naming each one that isn't, since the
delete skips a live path without a word. So a bar ends with the store and the memory root as they
began, or says which paths it couldn't free. Each round says on stderr how many store paths it
added, the bytes they take and where they're listed.

`bar --leave-added` leaves those paths in the store, for a caller that deletes them with others of
its own. Every deleting call makes the daemon walk the whole store's links, so several jobs whose
paths go in one call pay that once. The bar does the rest of its clean, so nothing roots or holds
the paths, and it says how many it left and where the lists are. A bar that fails lists them too.
One that's killed lists only the rounds it finished.

A round's paths follow from its seed or salt. So until they're deleted, a later bar whose rounds
reach the same one finds them, and its cold build isn't cold. Give it a seed or salt that's clear of
the first bar's rounds.

### A time limit between rounds

`bar --start-rounds-within <seconds>` starts no round, timed or counted, that many seconds after
the first one started. The first round always runs, and one that started always finishes, so the bar
ends later than its limit by up to a round and its clean. It says which round it didn't start, and
exits as a bar that ran them all does, so read how many rounds its records hold.

### A disk stop

`bar --stop-at-used <path>=<bytes>` holds a round back from that many bytes in use on the filesystem
the path is on, counted as `df` counts them. A round would reach the stop when the bytes in use,
with as many bytes added as the most any round before it added, reach it.

- Before such a round, the bar deletes what the rounds before it gathered, in one call, says what
  that freed, and goes on.
- A round that would still reach the stop isn't started: the bar deletes what its rounds added and
  fails naming the stop.

The stop makes room by deleting, so `--stop-at-used` and `--leave-added` are refused together.

## Timing the derivation executor

`bar --executor derivation` times every Shikumi build as one derivation per unit, as CI and the push
path build, against the same Cargo builds. It runs the rows of the round's own copy alone, since the
others measure an owner's work and the memory root, which such a build has neither of.

## Timing only some rows

`bar --row <scenario>` times only the rows given, with the cold row they measure against.

- A row of the round's own copy runs with every row before it there, since it builds on them.
- It takes a row in a copy of its own in that copy, other than the short-memory row, which is sized
  from a row of the round's own copy.

The cold runs and the overhead measurements do the same for each iteration.

## The verdict

`shikumi-bench verdict` reads the bar's records and gives a row for the cold build and each edit.
It opens with a few sentences, wrapped to a terminal's width: how many rows met the bar, failed and
tied, then for each row that failed, why in words, both medians and whether Shikumi was slower or
faster in its typical round.

A table lined up for a terminal follows, the one the verdict is read by: each row's medians in
seconds, how it went against Cargo in words, how many of the rounds Shikumi won, and its verdict.
A second table holds each row's other figures:

- the ranges of wall time for both candidates;
- both sides' CPU as the machine's;
- the floor and what ran around the tools;
- the same row from the last campaign's records, which `--baseline` names;
- the range of the paired differences.

A fixture names its row by its shape, not its seed or salt, so the rows line up across campaigns.

### Pairs

A row is judged on its pairs: in each round the two candidates built one after the other, under
whatever load the machine had then. So the table gives Shikumi's wall minus Cargo's for every round,
with the median and range of those differences.

Each row in a copy of its own is set beside its control: both rows' Shikumi median and worst round,
and Cargo's worst. A row whose Shikumi rounds spread wider than Cargo's in the same rounds is named,
to be broken down by its parts rather than averaged.

### The machine through each round

A table of the machine through each round follows, over both candidates' builds in it:

- the outside cores, the machine's CPU less the job's over the builds against their walls, so the
  job's own cgroup and the daemon's are left out;
- the least memory available while a build ran, "not read" for a record without it, and the least
  swap free as a build started;
- the pages swapped and the time every task fully stalled on memory and on I/O across them.

### Meeting the bar

| A row | When |
| --- | --- |
| meets | the median of its differences is below zero |
| ties | that median is zero |
| fails | that median is above zero, Shikumi's median is above the last campaign's, a Shikumi build waited for something its trace didn't say, or a poll of a Shikumi build held its worker |

An unexplained wait is a step past its reasons by more than 5 ms once its worker's wait for a CPU is
taken off, judged whole where no wait was recorded. The table names the steps, and gives per row the
CPU wait on a line of its own and how many steps the bound alone counts. A held worker is a task
poll that held its worker past the same bound, judged the same way, which the trace names by where
the task was spawned and the table names with its round and how long it held. None of those has a
margin: a spread of differences is answered with more rounds.

A poll still under way as its trace ended, whose worker may only have been waiting for a CPU then,
fails nothing. The table counts such polls and names each.

### The floor and the critical path

Each row also sets the floor beside both wall times: rustc's, the linker's and the build scripts'
own runs along its median round's critical path, which each Shikumi record carries from its trace.
Beside it is what ran around the tools: the builder's share of the compile and link steps on that
path.

The rest of the path is broken down by what it was spent on. A wait for a full resource is split by
what its holders were doing over it, its holders being units and the steps a queue names as holding
it. Any of the path that isn't the compiler, the linker or a full resource is named as a finding. A
gap a busy poll covers is its own work only as far as its line shows it ran on its CPU, and the
rest is named polled: the poll ran or was off its CPU, and the trace can't say which.

### Cargo's critical path

Cargo's records carry no critical path, since Cargo writes no per-unit timing unless it's asked to,
which changes the command the bar times. With `--cargo-paths`, each timed round builds Cargo's side
again, untimed and with `--timings`, in a copy of its own that follows the timed one's. It appends
Cargo's critical path for each build in a published schema at version 6.1:

- rustc's runs;
- waits for a job slot while every job ran a rustc;
- what Cargo's report doesn't name, to its 10 ms resolution.

These sit beside the timed walls and never in them. A row whose path crosses a compile that didn't
say when its compiler ran isn't measured.

### Two Shikumi builds

Each Shikumi build a run timed has rows of its own, named by its package's and toolchain's store
hashes. Each is paired with the Cargo build of the same round and never with the other Shikumi
build's. The two are set against each other only in a table of their own: their difference in each
round both built, each on its own salted copy of the one workload, which judges neither.

## Operation counts

After its timed rounds a bar runs `--counted-rounds` more, one by default. Their builds of every
candidate run under a seccomp listener that counts the calls their process trees make, the ingest
owner's included, by the program that made each. The calls counted are syncs, creates, unlinks,
renames, mkdirs, rmdirs, mounts, unmounts and connects.

A counted build is slowed by its counting, so a counted round writes one line per build to
`--counts`, in a published schema at version 1.3, and no record. `verdict --counts` sets each
Shikumi build's counts beside Cargo's, as the counted rounds' median and per crate the scenario
builds. Counting needs Linux 5.8 or later.

## Placed directories, a diagnostic

`bar --place <directory>=<place>` moves one of the first Shikumi build's own directories, every
round, to a directory under the place given. `--second-place` does the same for the second build.
Without `--second-checkout`, the second build is the first's checkout, placed so, and timed in the
same rounds against the same Cargo builds. Two builds never place under one place.

The directories are `run-directories` (with the cache's front tier) and `state`. Each moves by a
link at Shikumi's path, made before the round's first build. Every round's end removes what it
placed.

The bench checks the state database's write-ahead log and shared memory land in the place. Every
record and count of a placed build names the placement, and its candidate's name ends with what it
placed, so its traces and rows are its own. `verdict` shows its rows only as diagnostics, with what
their numbers would give, and compares the two builds round by round. No campaign places anything.
