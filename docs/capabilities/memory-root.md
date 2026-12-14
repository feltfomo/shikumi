# The memory root

On Linux a build works in memory when the machine has room, so the file work around a compiler never
shares a disk's locks with it. It falls back to disk when memory is short or fills, and fails nothing
for it.

How it works: [the memory root](../architecture/memory-root.md).

| Capability | Status |
| --- | --- |
| Working in the user's memory root, on disk when it's short or full | Current, Linux; verified on NixOS only |
| Publishing session snapshots with no sync on the owner's path, synced by the upkeep and checked by their hash after a reboot | Current, Linux; verified on NixOS only |

A build works in `/dev/shm/shikumi-<uid>`, a directory of the user's own on the memory filesystem. It
holds the build's run directories, the cache's front tier, and the sessions its runs work on. A
worktree's incremental sessions rest on disk at their path in the worktree; a run in memory copies its
key's session in, works on it there, and the worktree's owner writes it back to disk after the build,
once an edit.

| Property | Value |
| --- | --- |
| the reserve | 2 GiB free on the memory filesystem and available on the machine |
| a build works there | when the reserve holds as it starts |
| a worktree's sessions | at rest on disk; in memory only while a build's runs work on them, until its owner writes them back |

A build that starts under the reserve works on disk, its run directories, the outputs it hands over
and its runs' sessions all there. A build in memory that nears the reserve drains: its later runs go
to disk and work on their sessions there, so a session never grows in memory once the machine is short.
Each still seeds from its key's newest session, which a run on disk writes back from memory first
where an earlier build left it there.

The write-back, the sync of published snapshots and the sweep are the worktree's owner's last work,
and they run only while none of the user's builds does. A build that dies leaves its run directories
in memory until the next sweep, whichever worktree's owner runs it.

## When it doesn't fit

| When | What happens |
| --- | --- |
| a run's output or session doesn't fit in memory, as its own words or the free space say | it runs again on disk, once, and the build's later runs go there too |
| the machine's available memory nears the reserve while runs write in memory | the build's later runs go to disk, and the newest run in memory is stopped and runs again on disk |
| the machine's memory or the memory filesystem's room can't be read | the build works on disk, or goes there as near the reserve, and its build line says `unread` |
| the memory filesystem forbids execution | executables and proc macros' dylibs are placed by copy, said by name, and a place still holding an earlier build's copy of the same output is kept |
| `/dev/shm` isn't a memory filesystem, or is too small | builds work on disk |
| the machine restarts before the owner writes a session back | the session at rest on disk, or the key's snapshot, seeds the next run |
| the machine restarts before the upkeep syncs a published snapshot | the snapshot is held to its hash as it next seeds a run, and forgotten if it doesn't hold |

A build's trace says where its work was, and why, in its build line's `memory`. A unit that ran again
on disk says why in its `ran_out`. The reserve holds against the build's own writes; another program
that takes memory faster than a tenth of a second's readings can still carry the machine under it.
The memory filesystem's presence, size and limits are verified on NixOS only.
