# The owned sandbox

The owned sandbox runs a unit's program itself, in unprivileged Linux namespaces, showing it exactly
its declared inputs and what a daemon's sandbox would show its derivation. Each build slot keeps one
sandbox for its build and changes only what differs between runs. It's current, in
`shikumi-sandbox`, and [the executors](execution.md#executors) say where it sits beside one
derivation per unit.

What it gives you: [the owned sandbox](../capabilities/sandbox.md).

## Its invariant

A unit sees only its declared inputs, and nothing a run does reaches the next run in its slot.

Each run gets its own user, PID, IPC and UTS namespaces and a session keyring of its own.
It runs in its slot's network namespace, whose loopback stays down. The program has no capability
over its slot's namespaces, so it can change none of them.

A fetch is the one run with a network. Its slot runs in the caller's network namespace, shown the
machine's resolver configuration and hosts file, and what it fetched is kept only if it gives the
hash its derivation declares. The user's own settings, a `.curlrc` among them, are no more in its
view than in any run's.

Its store directory is its slot's view, which holds exactly its declared closure, every mount below
each input included, bound read-only, an input that's a link shown as that link. The inputs its
action names are each also bound read-only at the name the action gives it, as the Rust backend
names a library for its unit, with every input a node it reads names, through the nodes those name
in turn. Listing the store shows only those.

Its `/build` is a fresh tmpfs, and the slot's root is read-only to it. What it left in the view
beside its output, the view's mode, times, attributes and flags included, is put back before the
next run.

Its output is a directory the engine makes in a run directory, in [the memory root](memory-root.md)
or on disk, and binds at the output's path in the view for the run. So the program writes it
straight there, never into the view. After the run the slot checks it's still that bind and takes it
down, and the output is read there, whatever permissions it left on it, as a daemon reads a
builder's.

Descriptors it would inherit are closed at its exec, and its PID namespace dies with it, so nothing
it forked outlives it.

## The view

A slot's view is a tmpfs the slot's process mounts in its control namespace when it starts, at the
store's directory under its root, so it reaches the run namespace as every bind does, and keeps for
the slot's life. The host's filesystems never see it, so binding and taking down entries writes
nothing to disk. Shikumi reaches it through a descriptor of a detached copy of the same tmpfs, which
shows the entries' mountpoints as the empty directories and files they are.

Its output isn't in it, so what it holds in memory is its entries' mountpoints, the run's sorted
copies and whatever a program writes in the store directory beside its output, which a daemon's
builder would leave behind unread. That's 64 MiB at most, and an inode for each KiB of that. The
Rust builder's link leaves nearly all of what the copies don't take, since rustc works inside the
output, or, stopped at its metadata, in the run's own `/build`, which goes with the run.

A program that writes more bytes or more files is refused with ENOSPC, and its unit fails naming the
bound it reached beside its output. A slot whose view can't mount can't start, as any step of its
setup can't. The probe below mounts one as every slot does, so an engine whose views can't mount
names that step; there's no view on disk to fall back to.

No other bind may lie in the view, or in any writable bind, since only the view is emptied between
runs.

## Sorted copies

A disk lists a directory in an order of its own, so a program that lists its source could make other
bytes on another machine. An action names each input its program may list, and either executor shows
the program a copy of that input at the input's own store path, on a memory filesystem, whose every
directory lists in name order. One function in `shikumi-witness` makes the copy for both. It asks
the filesystem which order it gives back, fills the copy to suit, and reads each directory again
before it calls the copy sorted.

The program can't write the copy under either executor. Under a derivation, the program every
derivation starts with mounts it read-only in a mount namespace of its own. In the owned sandbox the
engine fills it in the slot's view before the run, the slot binds it read-only for the run, and the
next run's clearing takes it away.

One unit's copies hold at most 32 MiB and 32,768 files, directories and links together, counted from
the inputs themselves, so an input is sorted under both executors or neither. One that doesn't fit,
or that no copy could be made of, is shown as the store or the tree has it. The build warns once,
naming the first unit that read one and why.

A process can't leave a user namespace it has made. So under a derivation a child tries the
namespace and a mount first, and where the machine refuses either, the unit runs in the namespaces
its daemon gave it, on its inputs as they are.

## What a program can still touch

The view is a writable directory its program owns. From a mount namespace of its own, where an
entry's mountpoint is no mountpoint, the program can remove or rename that mountpoint, which takes
the bind away from the slot's namespaces too. It can do the same to its output's bind, which the
slot checks after every run, whatever it heard. The slot takes that bind down before the run's
scratch, since a view shown in a scratch is the view's peer and the scratch's unmount takes the
output's bind with it.

After a run the slot looks up each entry the run bound and checks it's still its bind of its source,
and does the same for every one it kept if it heard a change. When one isn't, or the output's bind
has moved, which leaves the run's directory bound in the view under a name the slot never made, the
slot starts again with new namespaces and a new view. An unmount it can't make ends it.

## Hearing a change

The slot's process watches the view and every directory above it for an entry renamed or removed,
and its own namespace for a mount leaving. Only an event naming an entry or a directory on the way
to the view counts, or one saying a watch or events were lost. What a program does to its own files
there, such as writing its output, isn't a change to an entry. Where the watch can't be had, it
looks every entry up after every run, and at a user's inotify limit the build says which setting to
raise.

## Trees a program wrote

Whatever Shikumi removes from such a tree, empties of it or copies out of it, it walks by descriptor
without following a link, so a link the program swapped in leads nowhere. Shikumi removes the trees
it made itself the same way. The Rust builder removes no tree: rustc collects the sessions it
replaced itself. The gate's `lint-removal` check holds the walk.

## Build slots

A slot keeps one user namespace and two mount namespaces in it for its build, and its view. One
mount namespace is the run namespace a program runs in. Beside it is a control namespace where every
host path still resolves, which makes the binds the run namespace sees.

Between runs the slot changes the view by the difference in entries, so a path the last run had and
this one doesn't is gone, and keeps its mountpoints. One an entry the run removes leaves is renamed
to the one an entry it adds needs, so the view's directory work is a name changed per path that
changed.

The slot's process is the init of a PID namespace of its own, so every process its runs start is
ended with it, whatever it did to itself, and it dies with Shikumi's process. So a slot ends with
its build however the build ends, the engine killed outright included. Its view's memory goes with
the last descriptor of it, once its processes have.

A build's end ends its slots together, in one job on the blocking pool: every slot's process is
ended before any is waited for, and the job frees their views as it goes. A slot a unit held as it
failed or was dropped ends in a job of its own. A run that fails to set up ends its slot at once.

It needs Linux 5.12 or later.

## Why slots

Every per-path bind takes the kernel's global mount lock, so binding a run's whole closure for every
run would serialize every slot's setup on its reach. A slot takes the lock only for what changed
between its runs. A ready unit takes the free slot whose last closure differs least from its own,
compared off the runtime's workers, so the binds and unmounts a run pays follow how far its closure
is from one a slot already shows.

The engine hands a slot a unit's closure as its entries, the difference from the closure the slot's
last run had. It finds that difference by comparing the two in order, a path at a time. The slot
works out the run from that difference alone, and refuses one handed against any run but its last.

Clearing what the last run left in the view still reads each name there, in memory, since that
listing is what finds anything a run left. A watch could say where to look, but then what the next
run sees would rest on the watch having heard every change.

## What the program sees

The program sees what a daemon's Linux sandbox shows the action's derivation's builder: the same
arguments and environment with the output at the derivation's own output path, `/build` as its
working directory, uid 1000 and gid 100, `localhost`, and the daemon's `/etc` files. The model is
one definition in `shikumi-action`, read from CppNix 2.35.3 and Lix 2.95.4 and 2.96.0. The
conformance checks compare what a program sees under both executors on every implementation.

There are three differences:

- **Supplementary groups.** A daemon's builder has none, and an unprivileged sandbox can't drop its
  caller's, since mapping a group needs `setgroups` denied.
- **The jobserver** in `CARGO_MAKEFLAGS`, which decides how many threads a program runs, never what
  it writes.
- **An owned run's output is a directory.** The owned sandbox makes the output before the program
  starts, an empty directory bound from its run directory, which the build's work place puts in the
  memory root when there's room and on disk otherwise, where a daemon's builder starts with nothing
  there.

A program that writes into the output, or runs `mkdir -p $out`, sees no difference. One that runs
`mkdir $out` fails, and one that removes or moves it fails its run, since what it wrote then isn't
in its run directory. An action records which it writes, a directory or a file, and one that writes
a file is built as its own derivation, which the build says. The Rust backend's actions all write
directories.

## What a build says of its sandbox

A derivation's build judges its own view, since its daemon says nothing of it. It saw a daemon's
sandbox when it works in `/build`, is process 1 of those it can see, can name no user but its own,
has no network interface but its own loopback, sees no mount a daemon's sandbox doesn't make, and
finds no name in the sandbox's own directories that the sandbox doesn't put there. The line names
each way the view differs, the first 16 of them, with where.

An output built with a path an administrator added to the daemon's sandbox is asserted, whether or
not its unit read there. A daemon mounts an added file or directory, and copies an added symlink,
which shows only as a name. The names are read once nothing else differs, since a build with no
sandbox would list its machine's whole store.

The line can't tell what a build did, only what it could see. It also can't tell:

- whether a store path was added, mounted or as a symlink, since each input is there the same way;
- what an administrator put at a path every sandbox has, such as `/bin/sh`, or in `/build`;
- whether a file it was shown had been changed first;
- whether system calls were limited.

## Availability

Unprivileged user namespaces aren't everywhere.

| Where | What stops it |
| --- | --- |
| Ubuntu 24.04 and later | AppArmor restricts them by default (`kernel.apparmor_restrict_unprivileged_userns = 1`; 23.10 shipped it at 0): the namespace is made, but every capability in it is denied |
| Debian | `kernel.unprivileged_userns_clone = 0` and `user.max_user_namespaces = 0` refuse the namespace itself |

So the engine probes before it relies on the sandbox, by setting one up the way every run does, its
view included. When it can't start, every unit runs as a derivation. The engine says which setting
stopped it and what would lift it, or, when the probe failed before any namespace was tried, that no
setting is to blame.

The view is a tmpfs mounted inside the slot's unprivileged user namespace, as the root already is.
Whether every distribution's policy allows that, Ubuntu's AppArmor restriction among them, is
unverified until the platform matrix checks it.

What the sandbox's escape tests attack is on [the invariants page](invariants.md).
