# The owned sandbox

Shikumi runs each unit's program itself, in a sandbox that shows it exactly its declared
inputs and what a daemon's sandbox would show its derivation. Where the sandbox can't start, every
unit runs as a derivation, and Shikumi says why.

How it works: [the owned sandbox](../architecture/sandbox.md).

| Capability | Status |
| --- | --- |
| The owned sandbox | Current |
| Falling back to derivations where the sandbox can't start, saying why | Current |

Shikumi runs the unit's program itself and keeps its output in Shikumi's cache, addressed by
content.

| It needs | |
| --- | --- |
| a kernel | Linux 5.12 or later |
| namespaces | unprivileged user namespaces |
| a store | the local daemon's |

## What a unit sees

A unit sees only its declared inputs and their closure, read-only. The program sees what a daemon's
Linux sandbox would show the unit's derivation: the same arguments, environment, output path,
working directory, user and `/etc`. The exception is the daemon's empty list of supplementary
groups, which an unprivileged sandbox can't drop.

It has no network and gains no privilege, and nothing it starts outlives it, its slot or Shikumi's
process. Nothing a run leaves, in the filesystem, the mount table, its inputs' binds, a process, an
IPC object or a keyring, reaches the next run in its slot. An output is taken whatever permissions
its program left on it.

| Limit | Value |
| --- | --- |
| a source a unit's own code may list | read as a copy that lists in name order, at most 32 MiB; a larger one is read as the disk has it, and the build says so |
| an owned run's output | a directory the engine makes before the program starts; an action that writes a file as its output is built as a derivation, and the build says so |
| what a program writes in the store directory beside its output | at most 64 MiB and an inode per KiB of that; past either, the program fails naming the bound it reached |

A build keeps the outputs it wrote until it returns, then hands them to the cache, and sets aside
what's left for its engine's remover, so no removal runs beside a unit's compile.

## Where the sandbox can't start

Every unit runs as a derivation, and Shikumi says which restriction stopped it and what would lift
it:

- Ubuntu's AppArmor restriction, on by default from 24.04;
- `kernel.unprivileged_userns_clone`;
- `user.max_user_namespaces`;
- a kernel without user namespaces.
