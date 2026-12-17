# Placing docs

Where a doc goes depends on the question its reader brings. Shikumi is one project, so there's one
tree, and each top-level directory answers one question.

## The tree

```text
docs/
  README.md          the front door: every page by title and first sentence
  philosophy.md      Shikumi's laws, which every other page answers to
  capabilities/      what Shikumi gives you: the map, README.md, and a part per responsibility
  architecture/      how it works inside: the map, README.md, and a part per responsibility
  bench/             measuring Shikumi: the harness's map, README.md, and its parts
  reference/         pages to look things up in: the map, README.md, an internal API's calls and
                     the generated references
  guides/            how to work here: contributing, writing, placing, maintaining, the language
                     style guides and the page-type guides
  records/           what a measurement, investigation or audit found
```

A directory is created only when it has a page to hold. A how-to or tutorial for something built
gets `how-to/` or `tutorials/` at the top when the first one is written.

## Which directory

| You're writing... | Page type | Goes in |
| --- | --- | --- |
| what Shikumi provides, with each capability's status | reference | `capabilities/` |
| a contract's fields and versions, summarizing its schema | reference | the part of `capabilities/` that owns it |
| an internal API and which call to reach for, or a page generated from a definition | reference | `reference/` |
| how Shikumi is put together, its owners, flows and invariants | explanation | `architecture/` |
| what the benchmark harness provides to whoever measures | reference | `bench/` |
| the rules for changing this repository, a style guide, or a page type's guide | guide | `guides/` |
| what a benchmark run or investigation found | record | `records/` |
| steps to run, add, debug or release something built | how-to | `how-to/` |
| a guided first use for a newcomer | tutorial | `tutorials/` |
| a roadmap, a plan or research toward a decision | none | outside this repository |

## Maps and parts

`capabilities/`, `architecture/` and `bench/` each open with a map, their `README.md`, which a
directory listing shows first. The map says what the directory covers and lists every part with a
line on what it owns. A part holds one responsibility; when it grows past [the writing guide's page
target](writing.md#keep-it-light), it splits by responsibility, and the map lists the new parts.

A responsibility that has both a capability and a mechanism has a part on each side under the same
file name, such as `capabilities/memory-root.md` and `architecture/memory-root.md`. Each opens with
a line linking its twin: "How it works:" on the capability side, "What it gives you:" on the
architecture side. A part that has no twin links whichever pages explain or use it.

## The benchmark harness

The harness has a directory of its own rather than parts on the capability side. Its reader is
someone measuring Shikumi, not a repository adopting it, and it describes Shikumi's own tooling, not
something Shikumi provides, which is when
[the capability-pages guide](capability-pages.md#summaries-and-contracts) says to split. Its
mechanism is `architecture/bench.md`.

## Contracts

A machine contract's authority is its published schema, tracked beside the code that owns it, as
`bench/schema/` is. A page about a contract summarizes and links that schema, and never copies its
fields into a second authority.

A page generated from a definition, such as `reference/declarations.md`, goes in `reference/`, and
its generator and its gate check name that path. A contract's summary stays with the capability
that owns the contract, since its reader comes from there: the registry document's on
`capabilities/registry.md`, the lock's on `capabilities/lock.md`. `reference/` holds what a reader
looks up across capabilities, such as every field a declaration may hold, or how to call an internal
crate such as shikumi-parallel.

A capability nobody has built gets its line on its capability part and nothing else: no how-to or
tutorial for a feature that doesn't exist.

## What the docs leave out

The docs say what the repository is and what it requires of a change, for anyone, with whatever
tools they use. They don't say how someone works: no workflow, no assumed shell, editor or OS, and
no place for scratch. A tool the repository offers, such as the flake's dev shell, is described as
offered.

## AGENTS.md

An AGENTS.md isn't a doc. It's the short list of rules for its scope, and it points into `docs/` for
the reasons behind them. When a rule needs more than three lines of explanation, put the explanation
in a doc and keep one line plus a link in AGENTS.md. The root AGENTS.md is the only one; a directory
gets its own only when its maintainers set rules that bind it alone, and that file links up to the
root.
