# The memory root

On Linux a build works in memory when the machine has room, so the file work around a compiler never
shares a disk's locks with it. It falls back to disk when memory is short or fills, and fails nothing
for it.

How it works: [the memory root](../architecture/memory-root.md).

| Capability | Status |
| --- | --- |
| Working in the user's memory root, on disk when it's short or full | Current, Linux; verified on NixOS only |

A build works in `/dev/shm/shikumi-<uid>`, a directory of the user's own on the memory filesystem. It
holds the build's run directories and the cache's front tier. A worktree's incremental sessions never
go there: they work and rest on disk in Shikumi's cache, bound into each run wherever it works, as
[Rust below the crate](rust-incremental.md) says.

| Property | Value |
| --- | --- |
| the reserve | 2 GiB free on the memory filesystem and available on the machine |
| a build works there | when the reserve holds as it starts |
| a worktree's sessions | on disk, in Shikumi's cache, wherever the build works |

A build that starts under the reserve works on disk, its run directories and the outputs it hands
over both there. A build in memory that nears the reserve drains: its later runs go to disk, so
nothing a run writes grows in memory once the machine is short.

The sweep and the landing are the worktree's owner's last work, and they run only while none of the
user's builds does. A build that dies leaves its run directories in memory until the next sweep,
whichever worktree's owner runs it.

## When it doesn't fit

| When | What happens |
| --- | --- |
| a run's output doesn't fit in memory, as its own words or the free space say | it runs again on disk, once, and the build's later runs go there too |
| the machine's available memory nears the reserve while runs write in memory | the build's later runs go to disk, and the newest run in memory is stopped and runs again on disk |
| the machine's memory or the memory filesystem's room can't be read | the build works on disk, or goes there as near the reserve, and its build line says `unread` |
| the memory filesystem forbids execution | executables and proc macros' dylibs are placed by copy, said by name, and a place still holding an earlier build's copy of the same output is kept |
| `/dev/shm` isn't a memory filesystem, or is too small | builds work on disk |
| the machine restarts | what was in memory is gone: an output not yet landed runs again, and every session is on disk as it was kept |

A build's trace says where its work was, and why, in its build line's `memory`. A unit that ran again
on disk says why in its `ran_out`, and whether its run again placed what the failed run's compiler
finished or compiled again, in its `again`. The reserve holds against the build's own writes; another program
that takes memory faster than a tenth of a second's readings can still carry the machine under it.
The memory filesystem's presence, size and limits are verified on NixOS only.
