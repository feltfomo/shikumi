# Other measurements

Beside the bar, the harness times the Rust backend and the engine's overhead on their own, compares
one crate's rustc between Cargo and Shikumi, measures the store's own operations, and breaks any
run's CPU down by step.

## The Rust backend through the product

`shikumi-bench backend` times `shikumi build` on generated workspaces with either executor, as the
baseline times `cargo`, and appends a cold record per build. Each build's workspace is new to the
store and its state directory its own, so every unit runs and none is seeded.

Its buckets come from the command's trace, and its outputs from its state database. An untimed build
by the other executor, with its own state, is the reference its outputs are checked against.

## The engine's overhead

`shikumi-bench overhead` builds the overhead fixture through the engine with either executor, every
unit new to the store. It appends a record per build whose buckets come from the build's own trace,
which `--traces` also writes out.

With `--again` it builds the fixture once untimed and syncs the disk, so the first build's writeback
isn't timed. It then times a second command over the same state, unchanged or with one leaf edited,
and writes that command's trace, from which the hold's share of a no-op or an edit is read. An edit
runs the leaf and the units that take its output, whose identical outputs cut it off there. The
command stops if the second build runs anything else.

## One crate's rustc, compared

`shikumi-bench compare-rustc` builds a generated workspace cold with Cargo and with `shikumi build`,
and makes a scenario's edit in both. It then sets the named crate's rustc, and the builder that starts
it, side by side:

- every argument, variable and working directory that differs;
- every file each created, renamed or removed, by directory, with every link followed and the mount
  the directory is on.

## The store's own operations

| Command | Measures |
| --- | --- |
| `store populate` | fills a store to a size |
| `store gc` | the daemon's collection while a worktree's root generations keep part of a fresh unit set, one record per collection |
| `store delete` | one `nix store delete --skip-live` naming what the worktree stopped rooting, still-rooted units among them, checking the delete took nothing else |
| `store delete --one-path` | one call naming a single path nothing refers to |

All of them change the store for good, so they refuse to run on a machine whose store isn't declared
disposable. The flake's `measure-gc-*` packages are NixOS VMs that declare theirs, one per
implementation and store layout: the image with an overlay, the same with auto-optimise-store, and a
plain ext4 store. They're never part of the gate.

## A run's CPU by step

`shikumi-bench cores record --out <file> -- <command>` runs a command and samples the machine and the
command every 100 ms. The command can be the gate's `nix run .#gate -- --log-format internal-json`,
a measured job or a reading. The record is JSON lines in a published schema at version 2.10, which
reads records at 2.0 to 2.9 too, and the recorder prints its own CPU over the run. Its header says
whether the kernel kept each task's delays (`kernel.task_delayacct`), the user's setting, which the
recorder reads and never changes.

Each sample holds:

- each CPU's run time from `/proc/schedstat`, beside its tick-sampled busy from `/proc/stat`;
- every process's CPU time and cgroup;
- the exact `usage_usec` of the cgroup v2 the command runs in, of every step cgroup under it, and of
  every Nix daemon connection's unit under `system-nix\x2ddaemon.slice`;
- each step cgroup's own stall on I/O from its `io.pressure`, which cgroup v2 keeps without the io
  controller, and its `pswpin`, `pswpout`, `file_dirty`, `file_writeback` and
  `workingset_refault_anon` from its `memory.stat`. A count the cgroup doesn't give is null;
- `/proc/vmstat`'s compaction counters and pages swapped in and out, and the machine's I/O stall from
  `/proc/pressure/io`;
- each block device's sectors written, from the seventh field of its `/sys/block/<device>/stat`, so
  what reached each device is set beside what each process passed down;
- the machine's memory: `MemAvailable`, `Shmem`, `AnonPages`, `Dirty`, `Writeback` and `Cached` from
  `/proc/meminfo`, what's used on the memory filesystem the memory root is on, and the stall on memory
  from `/proc/pressure/memory`. A memfd's pages count in `Shmem` and not on that filesystem, so a
  near-reserve row's load is told from the root's own pages;
- each listed process's block-layer reads and writes from its `/proc/<pid>/io`, which `cores read`
  sums by where each process ran and by its name, and per step by process. Beside them come its
  `rchar` and `wchar`, the bytes it passed through read and write calls, to files, pipes, sockets and
  the terminal alike. They're counted on any filesystem, so they're an upper bound beside the block
  bytes, and the reading never places them on a disk or a filesystem.

The record also holds the build starts and stops Nix reports, and the step marks any process writes
on the command's stderr. Every other line of the command's stderr goes in the record as it came, with
when it came, so Nix's internal-json activities, such as a copy into the store, keep their times.
Nix's messages and build log lines still reach the terminal.

A job runs in a cgroup of its own, as the run queue's scopes and `systemd-run --user --scope` give
it. A host without the run time, the command's cgroup or the daemon's slice is named in the record
and on stderr.

### Step marks

`cores mark <start|end> <name>` writes a step mark for a script. The bar marks its setup, open and
close, each round and each step of a round:

- its write, preparation, edits, flushes, builds, check, reference builds, records and clean, with a
  reference copy inside the edit that needs one;
- the clean's move aside, tree removal, memory sweep and store delete;
- the store delete's check, start, names and wait for the daemon, the wait split by the daemon's own
  log into its lock, its roots, the paths it deletes and its sweep of `.links`.

Each flush's start mark carries the `Dirty` and `Writeback` bytes `/proc/meminfo` gave just before
its sync. Inside each build it marks the parts in turn, each ending as the next starts: the lead edit
and lead build, the timed edit, the timed build, the owner wait, the trace and outputs read, Cargo's
check, the record, Cargo's timings and what's kept.

### Counted steps

`cores step <name> -- <command>` runs a command as a job step in a cgroup of its own, made under the
job's cgroup, which the recorder names to its command in `SHIKUMI_CORES_JOB_CGROUP`. The step's
process moves itself in, so everything the command starts is counted there however short-lived. At
the end it moves itself and anything left running back to the job's cgroup, reads the emptied
cgroup's CPU, writes that read in its end mark, and only then removes the cgroup.

The bar counts each timed build this way, Cargo's and each Shikumi build's, named by round, scenario
and candidate. A step that can't have a cgroup of its own runs uncounted, and its mark names why:

- no job cgroup, or a job cgroup that's the root;
- a process already outside the job's cgroup itself, inside another step's say;
- a read-only cgroup filesystem, permission denied, or a refused move;
- a cgroup that couldn't be emptied or read at the end.

Outside `cores record` a step just runs its command, saying so on one line. Either way it exits as
the command did.

### Reading a run's CPU

`cores read <file>` first prints the time rule's split: the job's wall as timed builds, owner waits,
lead builds and everything else. An owner wait, the wait after a timed Shikumi build for its ingest
owner, is Shikumi's own work that a user waits for. A lead build, cold or warm, is part of what its
row measures, so both count with the timed builds. `cores check <file>` prints the split and fails
when everything else is more than the timed builds, owner waits and lead builds together.

Then `cores read` sets exact totals beside sampled rows, each total ending in a remainder of its own.

| Total | Rows |
| --- | --- |
| the job's cgroup | the command's process tree, counting only its processes listed inside the cgroup and outside every step's; the recorder; the cgroup's other processes; a row per counted step holding its cgroup's final read exactly; the cgroup's CPU none of those accounts for |
| the daemon connections a process of the command's tree opened, matched by the client pid in each unit's name | the builds; build processes no build claims; a signed remainder |
| the machine | the daemon's other connections, the command's processes moved out of its cgroup, other processes on the machine, and the machine's remainder, which add up to the machine's run time exactly, in nanoseconds |

A step whose final read never came keeps its last sampled read, and the reading says so; each
uncounted step is named with its reason. A connection that closed between two reads keeps its last
read, and the reading says how many did and over how much wall.

The tick-sampled busy is a line beside it, outside the sum, since it misses time tasks moving between
CPUs spend running. It's the machine's figure only for a record without run time, which says so.

The reading then gives each row's wall, CPU time and cores busy, then cores busy over time per step
in `--bucket-ms` buckets. Then come the marked steps, nested and outside the sum, each with its wall,
the command's CPU and the machine's inside it.

`--records <file>` adds each timed build's timer, Shikumi's and Cargo's, as the machine wrote through
it. A timer is its build's process from the first sample that listed it, for its record's wall, so
it starts within a sample's interval of the build. Over it come the machine's stall on storage I/O,
each block device's bytes written and the processes' bytes dirtied, the biggest writers named, each
parent less the children it reaped inside the timer. The two counts are printed side by side and
never taken from each other. A process's bytes are counted as it dirties a page, and a device's as
writeback sends them, after any compression and maybe after the timer.

`--timings <report> --timings-from <step>` reads a cargo build the command ran against its CPU. The
report is cargo's `--timings` page, and its times count from where the record's step `<step>` starts,
which the job marks just before it runs cargo. The reading follows the build's chain back from the
unit that ended last, each step to the unit that released it latest. A library's metadata releases at
its frontend's end, and a whole build at its end.

It gives each chain unit's window, from its release
to the next one's, with the command's CPU, cores and idle core-seconds of the record's CPUs. The
windows cover the build's wall once, and the command's CPU outside them is a remainder of its own.

`--trace <file>` reads a trace the command wrote, such as `shikumi registry document --trace`'s,
against its CPU. Each of the trace's spans without a unit is a part, and so is each stretch between
spans that no span covers. Every part gets its wall and the command's CPU inside it, split by
program into each program's own processes and the children it reaped that no sample listed. The parts'
walls add up to the extent from the first span's start to the last span's end, printed after
them, and the command's CPU outside that extent is a remainder of its own.

Uncovered stretches under
1 ms, which back-to-back steps leave, are summed into one row. A part marked `*` holds no whole
stretch between two samples, so its CPU is only its stretches' CPU in proportion to its time.

Under a keyed-stage span that says its work by kind come its workers' times: making directories, opening
and reading sources, creating copies, writing and closing them, hashing, setting modes, other work on a file, and
waiting with no file in hand. They add up to the workers' whole time, threads times the wall.

`registry-stage --root <dir> --trace <file> [--without-stage-parts]` makes a repository's registry
document once through the registry's library, its trace written as `shikumi registry document
--trace` writes one. With `--without-stage-parts` the keyed-stage spans are recorded without their
work by kind, so pairs of runs read what recording that work costs. It reads its declaration layer
from `SHIKUMI_NIX`, as the installed `shikumi` does.

`cores parts --record <file> --trace <file> ...` reads several runs that way, each record paired with
its trace by order, and then sums them. Each step's spans become one row with their count, and every
stretch no span covers becomes one more. The runs' extents and the CPU outside them are summed the same
way. Each run's memory over the whole run follows its parts, and one row reads every run's together.

A build claims the build user whose span of live processes starts near the build's start and ends
within two samples of its stop, so builds that start together are told apart by when each ends. A
build with two such spans or none, or a span two builds could claim, is a tie, and the tie's CPU
stays on its own line.

The reading ends with each marked step's growth in the compaction counters and kcompactd's CPU over
it, leaving out steps with none. Each marked step's memory follows, over the samples inside it and
the ones around it: the least `MemAvailable`, the most `Shmem`, `AnonPages` and memory-filesystem use,
and the memory stall's growth. Then come the flushes, each with its wall beside the dirty and
writeback MiB it started with, summed by the step around them and over every flush, with unread
readings counted and named.

Last comes each marked step's stall on I/O over the same samples, some and full:

- the machine's;
- the step's own cgroup's;
- the remainder, the rest of the machine's tasks, which no count names;
- beside them, the pages the machine and the step's cgroup swapped in and out, the most dirty and
  writeback, and the processes that wrote inside the step, each by its pid.

A writer's row holds what the samples saw it write. Bytes a child wrote that no sample listed land
on the process that reaped it: all of a child that ran between two samples, and what a listed child
wrote after its last listing. So the step's writers add up to what was written, but the split
between a child and its reaper isn't exact.

A step with no cgroup of its own says so, and a count its cgroup didn't give reads as not read,
never as none. Without the kernel's delay accounting a step's own stall isn't split between the
processes in its cgroup, such as a build and its owner, and the reading says so.
