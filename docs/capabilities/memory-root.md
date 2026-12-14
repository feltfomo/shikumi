# The memory root

On Linux a build works in memory when the machine has room, so the file work around a compiler never
shares a disk's locks with it. It falls back to disk when memory is short or fills, and fails nothing
for it.

How it works: [the memory root](../architecture/memory-root.md).

| Capability | Status |
| --- | --- |
| Working in the user's memory root, within its bound, on disk when it's short or full | Current, Linux; verified on NixOS only |

A build works in `/dev/shm/shikumi-<uid>`, a directory of the user's own on the memory filesystem. It
holds the build's run directories, the cache's front tier, and the worktree's incremental sessions,
which keep their path in the worktree as a link.

| Property | Value |
| --- | --- |
| the reserve | 2 GiB free on the memory filesystem and available on the machine |
| a worktree goes there | when it first builds, if the reserve holds |
| the sessions' bound | a quarter of the memory filesystem or an eighth of the machine's memory, whichever is less, over all the user's worktrees |
| past the bound | the least recently built go to disk, and come back once they fit |

A build that starts under the reserve keeps the worktree's sessions there, and puts its run
directories and the outputs it hands over on disk. Its runs reuse those sessions only while the
machine keeps room above the reserve. Once it doesn't, each later unit works on a copy of its
session on disk, so it still reuses what the session saved and pays for the copy, and the worktree's
sessions in memory stay as they were for the next build. A session in memory grows as its run
writes, and would carry the machine under its reserve.

Copying a run's session from memory to disk once, and running seeded from the copy, would keep that
reuse without growing memory. Shikumi doesn't do that.

The moving, measuring and sweeping is the worktree's owner's last work, and it runs only while none of
the user's builds does. A build that dies leaves its run directories in memory until the next sweep,
whichever worktree's owner runs it.

## When it doesn't fit

| When | What happens |
| --- | --- |
| a run's output doesn't fit in memory, as its own words or the free space say | it runs again on disk, once, and the build's later runs go there too, their sessions staying in memory |
| a run's session in memory runs out of room the same way | it runs again once on a copy of that session on disk |
| the machine's available memory nears the reserve while runs write in memory | the build's later runs go to disk, the newest run in memory is stopped and runs again on disk, and a run whose session is in memory works on a copy of it on disk |
| the machine's memory or the memory filesystem's room can't be read | the build works on disk, or goes there as near the reserve, and its build line says `unread` |
| the memory filesystem forbids execution | executables and proc macros' dylibs are placed by copy, said by name, and a place still holding an earlier build's copy of the same output is kept |
| `/dev/shm` isn't a memory filesystem, or is too small | builds work on disk |

A build's trace says where its work was, and why, in its build line's `memory`. A unit that ran again
on disk says why in its `ran_out`, or in its `session_ran_out` for its session. The reserve holds
against the build's own writes; another program that takes memory faster than a tenth of a second's
readings can still carry the machine under it. The memory
filesystem's presence, size and limits are verified on NixOS only.
