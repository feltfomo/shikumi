# Environment

From the same declarations, Shikumi gives each IDE its project model and derives the repository's
tasks, shells, services, hooks and formatting, each per worktree. Apart from `rust-project.json` and
the environment variables a declaration holds, these are targets.

How it works: [environment features](../architecture/environment.md), each with one owner in the
core.

| Capability | Status |
| --- | --- |
| `rust-project.json` | Current |
| `compile_commands.json` | Accepted target |
| A project model for JVM IDEs | Accepted target |
| Steps, verbs and tasks | Accepted target |
| Environment variables declared on projects and toolchains, each once | Current |
| Those variables reaching shells and steps | Accepted target |
| Shells: activation, entry tasks, cached entry, the user's shell | Accepted target |
| Services | Accepted target |
| Hooks | Accepted target |
| Formatting | Accepted target |
| Formatting mechanism | Open |

## IDE project models

Every compiling backend also generates the IDE's project model, because the IDE can't read it from a
build tool Shikumi has replaced: `compile_commands.json` for clangd, `rust-project.json` for
rust-analyzer, and a project model for JVM IDEs.

`rust-project.json` comes from a finished build, which `shikumi build --rust-project` writes. A
workspace member's crates are rooted at its files on disk, and the standard library comes from the
toolchain's sources. Each build script's `OUT_DIR` and each proc macro's library are at their
outputs' stable names in Shikumi's cache, so writing it waits for nothing. A proc macro whose copy
is on a filesystem that runs no programs is named at a copy of its library under
`.shikumi/proc-macros/`.

## Steps, verbs and tasks

Status: accepted target.

- **Projects declare steps, never tasks.** Shikumi derives the tasks.
- **Verbs** are derived aggregates over steps. The defaults are `fmt`, `check`, `test`, `gate` and
  `gate-full`; a repository can rename them or add its own. The root verb aggregates every project
  and the remainder.
- **Ordering and selection are separate.** `after` orders steps within a run and never pulls a step
  into it. `afterVerbs` expands to every step a verb selects. A step that waits for a verb selecting
  it is refused.
- **Resource classes.** A step can be exclusive or shared within a run, and can hold named checkout
  resources as locks, taken in a fixed order. A lock is never an edge.
- **Requirement tags.** Free-form tags such as `gpu` or `display` reach the scheduler. The
  vocabulary belongs to the repository.
- **Lease hook.** A step class can be wrapped by a lease provider the repository names. Shikumi
  doesn't ship a lease.
- **Cached steps.** A step with fully declared inputs becomes a derivation and is skipped when
  they're unchanged.
- **Cached tests.** A test target is a derivation, so an unchanged test with unchanged inputs isn't
  run again. Execution follows nextest's model: list the tests, run each in its own process,
  partition stably.
- **Output.** A step's output is visible on success as well as failure.
- **Declared outputs.** A step declares the paths it writes, and two steps declaring overlapping
  paths are refused with both named.
- **Generated files.** A repository can declare files generated from the registry, such as
  CODEOWNERS. Shikumi writes them and a check reports drift.
- **Commands.** Named entry points on the shell's path, with argument forwarding and optional typed
  parameters.

## Shells

Everything here is an accepted target except the environment variables' declarations, which are
current.

| Target | Value |
| --- | --- |
| entry on a cache hit, when nothing changed | 0.2 s or less |

- **Activation replaces the path.** The caller's PATH doesn't leak in, and nothing is appended.
- **Entry tasks and banner.** A project can declare steps that run on shell entry, and a banner.
- **Cached entry** within the target above when nothing changed. Invalidation is exact.
- **Focused and global** shells follow the compositions.
- **Shells for the user's shell.** Bash, zsh and fish at least.
- **Entry refuses invalid declarations** instead of opening a shell over them.

### Environment variables

Environment variables are declared under `env` on projects and toolchains: text, or where in a
catalog package a variable points, `{ package = "jdk"; path = "lib"; }`, which the toolchain context
resolves. The registry document carries every variable's name and value. That they reach shells and
steps alike is a target.

A shell gets each variable from one place, so a second definition among a shell's sources is refused
with both files named. A project's variable and a toolchain's variable of the same name are two
definitions like any other: there's no precedence between them. The global composition's shell holds
every source, so there each variable has one definition across the repository. `PATH` is refused,
since the shell sets it from its packages.

## Services

Status: accepted target.

- **User-level services.** A project declares long-running workers that run in the checkout: started
  by name, foreground or background, one instance per worktree, stopped with SIGTERM and then
  SIGKILL after a timeout. A service runs without entering the shell.
- **Readiness, dependencies, logs and restart policy** are part of a service declaration. Background
  services run under a per-worktree Shikumi supervisor that applies the restart policy, so restarts
  work whether or not a Shikumi command is running.
- **Native services.** Shikumi provides the unopinionated ones most repositories need. A project
  declares its own by pointing at a program. A doc tool is a service the repository declares, not
  one Shikumi ships.
- **Soft pre-run services.** A bounded advisory service can run before steps without ever failing a
  verb.

## Hooks

Status: accepted target.

- **Derived from the registry.** Per-project format and lint hooks, scoped to the project's
  directory, plus remainder hooks. Each staged file is checked by exactly one format hook and one
  lint hook.
- **Per worktree.** Each worktree owns its hook shims. Removing one worktree leaves the others
  working.
- **The installer owns its shims.** It writes them, retires stale ones and reports drift. A
  conflicting hooks path fails setup and stops shell entry.
- **No shell needed.** Hooks run on a fixed tool path.

## Formatting

Status: accepted target.

- **A format multiplexer** owned by Shikumi. Formatters are declared per project scope, with the
  remainder as its own scope. Each file has exactly one formatter.
- **A missing formatter fails only its own scope.** treefmt v2 refuses to start at all in that case.
- **The cache is shared across worktrees**, keyed by file content and formatter identity.

### Formatting mechanism

Status: open.

The candidates are wrapping treefmt or building Shikumi's own. Either has to keep the guarantees
above, including a missing formatter failing only its own scope.
