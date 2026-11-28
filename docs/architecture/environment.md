# Environment features

Each environment feature has one owner in the core, and each reads the registry document rather than
its own copy. Background services run under a per-worktree supervisor of Shikumi's own. All of it is a
target.

What it gives you: [environment](../capabilities/environment.md).

| Owner | Owns |
| --- | --- |
| Task engine | verbs, steps, `after` and `afterVerbs`, resource classes, checkout locks, requirement tags, the lease hook, soft edges for advisory pre-run services, and cached steps as derivations; ordering and selection are different relations in its graph |
| Service manager | per worktree, independent of the shell, under [the supervisor](#service-supervisor) |
| Hook installer | writing, retiring and reporting its own shims under the worktree's hooks path, and dispatching staged files to exactly one format and one lint scope each |
| Format multiplexer | one formatter per file, scoped per project, with a content-keyed cache shared across worktrees; whether it wraps treefmt or is Shikumi's own is **open** |
| Shell activation | building the environment from the cached context, replacing PATH, and emitting the activation for bash, zsh or fish |
| Query and trace | the affected query, dependencies, reverse dependencies and "why did this rebuild", plus build traces with time by phase |

## Service supervisor

A background service runs under a per-worktree Shikumi supervisor process, which owns every service's
process group, readiness, logs, restart policy and shutdown. The supervisor lives exactly as long as
at least one service in its worktree does, and exits when the last stops. Shikumi uses its own
supervisor rather than systemd `--user` or launchd, because not every Linux runs systemd and one
implementation behaves the same on every platform.

Its lifetime rules, each with a test that drives it:

- **Supervisor death.** Per-worktree state records each service's pid, process group and start time,
  so a reused pid isn't mistaken for a live service. If the supervisor dies, the next command adopts
  or stops the orphaned services before anything starts. Test: kill -9 the supervisor, start the
  service, get exactly one instance.
- **No exit race.** One per-worktree lock decides supervisor lifetime. The supervisor exits only while
  holding it with zero services, and a client that finds no live supervisor under the lock starts one.
  Test: start and stop in a tight loop from two processes, never two supervisors and never a lost
  start.
- **Worktree removal.** A supervisor whose worktree directory is gone stops its services and exits.
  Test: `git worktree remove` with a service running.
- **Version skew.** The control protocol carries a version. A CLI that finds a supervisor on another
  version either speaks that version or asks it to hand its services over to the new binary. It never
  sends a command the old one would misread. Test: a newer CLI against an older supervisor.
