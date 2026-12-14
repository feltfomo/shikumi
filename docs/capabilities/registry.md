# Registry document

The registry document is one versioned JSON view of every project, produced from the declarations
without building anything. It's the same bytes from every worktree of a commit, so every tool that
reads it agrees on what the repository declares.

How it works: [the declaration layer](../architecture/declarations.md#producing), which produces it.

| Capability | Status |
| --- | --- |
| `shikumi.registry` version 1.0, with a published schema | Current |
| No store paths, no command lines, identical across worktrees | Current |
| No builds or reads of build outputs while producing it | Current |
| No state written into the checkout | Current |
| A read-only viewer | Current |
| Available as a store path to every step, command and service | Accepted target |

What keeps each evaluation to its keyed files, and builds nothing, is on
[the context cache's page](context-cache.md).

## The document and its schemas

The document is JSON with a published schema,
[`registry.schema.json`](../../crates/registry/schema/registry.schema.json), and a major and minor
version. A reader takes only the version it was built for, and refuses an unknown field.

Two more contracts sit behind it. The serialized declarations the checker reads, failures included,
have the schema [`declarations.schema.json`](../../crates/registry/schema/declarations.schema.json),
and each evaluation's answer has
[`evaluation.schema.json`](../../crates/registry/schema/evaluation.schema.json).

## What it holds

| Part | Held |
| --- | --- |
| each project | directory, summary, maintainers, dependencies, toolchain imports with the project each comes from, packages, environment variables, the toolchains it owns, steps, commands, services, extension metadata |
| the catalog | its systems, its package names, each override's reason and release |
| the composition | its focus, the remainder, the diagnostics |

A step's or command's command line and an override's build are declared and never copied in, and
neither is a package. The document names packages by their catalog name and holds no store path.

## Identical across worktrees

Two worktrees of one commit, at any paths, with any untracked files, produce the same bytes, on every
supported Nix. Every implementation serializes the same declarations and yields the same findings for
a declaration that doesn't inspect the evaluator. One that asks which evaluator it runs on, through
`builtins.nixVersion` or a test for a builtin, gets that evaluator's answer, as Nix gives it.

A string that carries the repository's location or a store path is refused. Source positions are
relative to the repository root, and the evaluation sees no environment variables.

## No state in the checkout

Producing the document writes nothing in the checkout.

## The viewer

The viewer prints the project list, one project's detail, the document, its findings, the
declarations as Shikumi read them, the toolchain context, the schemas and the declarations reference.
It runs from the repository root or is given `--root`. It refuses a document with a diagnostic the
same way every consumer does, rendering each finding against the repository's files.

Given `--trace <file>`, a view that composes writes the run's build trace there, as `shikumi build
--trace` does. It has a span for each evaluation, each step of placing its keyed copies, and each step of
setting up the store an evaluation reads. The keyed-copy stage's span also says its work by kind over
its files, and how long its workers waited with no file in hand.

```fish
shikumi registry list
shikumi registry show web
shikumi registry document --focus web
shikumi registry check --format json
shikumi registry declarations
shikumi registry schema declarations
```
