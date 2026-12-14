# Scheduling

A build's units run as dataflow on a fixed set of build slots, the unit heading the costliest chain
first, and every program shares one pool of tokens per core. A step waits only for data it needs or a
resource that's full, and its trace names which.

How it works: [scheduling](../architecture/scheduling.md).

| Capability | Status |
| --- | --- |
| Units scheduled as dataflow | Current |
| A crate's metadata and codegen as one process, its metadata released early | Current |
| One jobserver for the owned sandbox's programs and their threads | Current |
| Every step's wait named in the build's trace, and a late one found | Current |
| The descriptor table grown before the build's threads start, so no growth waits a grace period | Current, Linux; verified on NixOS only |
| Room for a large workspace's open descriptors, its programs given back their own limit | Current, Linux; verified on NixOS only |

## Dataflow

A unit starts as soon as its own inputs have outputs, never by graph level. At most a build's slot
count of processes run at once, whichever executor runs them. A unit holds a slot only while its
process runs, and a free slot goes to the unit with the most work still depending on it.

## No wait without a reason

A build's steps start as soon as the data they need exists, and wait otherwise only for a resource
that's full. Each step in a build's trace names what released it, and `shikumi-bench waits` names
every step that started later than that allows once its worker's wait for a CPU is taken off. The resources are:

- every core busy, every pooled connection in use, or the state database's write lock;
- a build slot;
- the room for unit work around a process, which a unit holds for its setup and for queueing its
  output, and not while it waits for a slot or runs;
- admission, which bounds the units set up, or setting up, and not yet in a build slot;
- a session's lock, or the worktree's ingest lock;
- the build's quiet, which work held until the last compiler ends queues for;
- one short step of the memory root's upkeep.

## Fused pairs

In the owned sandbox, a crate's metadata unit and codegen unit run as one rustc process, which holds
one build slot. The metadata unit is done, and its dependents start, once the `.rmeta` is written,
while codegen goes on. From an empty start its output is the bytes a derivation stopped at the
`.rmeta` gives; a seeded one is its own. One derivation per unit runs the two apart, and a trace says
which units ran fused.

## Jobserver

Every program the owned sandbox runs holds a token of one pool its command shares, a token per core,
and rustc takes one more for each codegen thread beyond its own. A derivation the local daemon builds
is told its share of the machine's cores, at least one, never through anything its hash covers. So
whatever one command runs side by side stays within the machine's cores, even on a daemon whose
`cores` is 0, unless the command is given more slots than the machine has cores.

A derivation built over `ssh-ng` is told nothing, since that daemon's machine has cores of its own.
Telling a local build its cores tells the daemon the client's Nix configuration for every other
setting that request carries, as `nix build` does.
[The jobserver's architecture](../architecture/scheduling.md#one-jobserver) says which.

## Open descriptors

A build raises its soft limit on open descriptors as it starts, so a workspace of thousands of crates
doesn't run out at the usual soft limit. A build that runs out fails saying its limit, its hard limit
and how to raise it.

| Who | Limit |
| --- | --- |
| a build, as it starts | its hard limit, instead of the usual soft limit of 1024 |
| a build under a hard limit of 1024, or where raising it is refused | the limit it was given |
| a program the build starts that doesn't set its own | the soft limit the build was given |
| `shikumi ingest` | its own, raised the same way |
