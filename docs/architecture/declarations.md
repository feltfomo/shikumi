# The declaration layer

The declaration layer turns a repository's project declarations into the registry document, which
the core reads, and into the toolchain context and shell environments. Its Nix half, `shikumi.lib`
in `nix/declarations/`, reads and serializes; its Rust half, the checker in `crates/registry/`,
judges. Composition, the catalog's reading of the locked nixpkgs, serialization, the checker, the
module adapter, the registry document and the toolchain context are current. Shell environments are
a target.

```mermaid
graph LR
  manifest["shikumi.nix<br/>manifest"] --> compose["compose.nix<br/>plan and read"]
  decl["project.nix<br/>shikumi.project { … }"] --> compose
  catalogfile["catalog/catalog.nix<br/>packages, overrides"] --> catalog["catalog.nix<br/>one package set per system"]
  nixpkgs["locked nixpkgs"] --> catalog
  compose --> serialize["serialize.nix<br/>values and positions"]
  catalog --> serialize
  produce["shikumi-registry<br/>producer"] -->|"one plan, then batches,<br/>pure, from the keyed copy"| compose
  produce -->|"one evaluation<br/>per system"| catalog
  serialize -->|"shikumi.evaluation<br/>or an error"| produce
  produce -->|"shikumi.declarations,<br/>failures included"| checker["checker<br/>(Rust)"]
  checker --> doc["registry document"]
  doc --> refusal["Registry::try_from<br/>the refusal"]
  refusal --> viewer["viewer"]
```

What it gives you: [declarations](../capabilities/declarations.md), and the
[registry document](../capabilities/registry.md) it produces.

## Owners

The Nix half, in `nix/declarations/`:

| File | Owns |
| --- | --- |
| `factory.nix` | `shikumi.project`, which marks a plain record as a declaration and changes nothing else |
| `vocabulary.nix` | `shikumi.lib.types`, whose constructors only build data |
| `serialize.nix` | turning any value into a tagged tree with source positions |
| `compose.nix` | the manifest, and which declaration and catalog files a composition reads |
| `catalog.nix` | the one package set: importing the locked nixpkgs for a system with the catalog's overlay, what evaluation can see of each package the catalog names, and the toolchain context |
| `layer.nix` | wiring the layer together once, for `default.nix` and for `produce.nix` |
| `call.nix` | calling a file with the arguments it names |
| `forced.nix` | the frame around every first forcing of a user's value |
| `produce.nix` | the requests the producer can make, and the frame that names a project in the evaluator's trace |
| `modules.nix` | the module adapter |

`default.nix` hands `shikumi.lib` to whoever imports the layer, and `produce.nix` alone asks for the
toolchain context.

The Rust half, in the `shikumi-registry` crate:

| File | Owns |
| --- | --- |
| `check.rs` | every judgement about a declaration and the catalog |
| `vocabulary.rs` | what each type accepts, and the one definition of each shape: the declaration record, the manifest's fields, the catalog's record and the field names they share |
| `document.rs` | the document's types, which are those records' serde shape with their descriptions, its schema and the refusal, and the one definition of a shell's sources and of who claims a name, which the checker reads too |
| `layer.rs` | what both halves name: each file the layer reads, the arguments it's offered, the fields read by name and the frames in a trace, written to `layer.json`, which the layer's Nix reads |
| `render.rs` | the text form of findings |
| `failure.rs` | reading an evaluator's error, the one place an evaluator's text is parsed |
| `evaluation.rs` | the contract of each evaluation's answer |
| `produce/` | the producer, which projects a composition holds and how they're evaluated, and the one function that builds every evaluation's command line |
| `context/` | [the context cache](context-cache.md) |
| `toolchain.rs` | the toolchain context's contract |
| `view.rs` | the viewer |

The `shikumi-lock` crate owns [the lock](lock.md). The `shikumi-contract` crate owns the machinery
every contract is written with: its name and version fields, checked strings, closed sets of names
and the canonical JSON rendering. The `shikumi` crate in `crates/cli/` only parses arguments and
lists subcommands.

## Entry point

`shikumi.lib` takes the nixpkgs source tree from whoever imports it.
`shikumi.lib.compose { root; manifest; }` is pure. It gives the serialized manifest, each listed
project's declaration file, the catalog's file and systems, and `read`, which serializes one project
from its file without reading the manifest again, so a caller can evaluate each project apart.
`shikumi.lib.catalog root { file; system; }` reads the catalog for one system. nix-unit tests call
both directly, with no CLI.

## One scope for everything a declaration reaches

`scope.nix` owns what every user file is evaluated with: each declaration, manifest and catalog
file, every file one of them imports, and nixpkgs. nixpkgs is in it because a user file is handed
its `lib` and package set, and its own importers take a user's path.

Its `builtins` lacks those the layer table withholds: every builtin that reaches a fetcher,
`getFlake`, `fetchTree`, `fetchGit`, `fetchTarball`, `fetchurl`, `fetchMercurial` and
`fetchClosure`. They're withheld whatever pure and restricted mode would make of a call, since
Determinate Nix lets `getFlake` read any flake, commit or directory on the machine, and `findFile`
with a `flake:` lookup-path entry does the same there.

Its `findFile`, which nixpkgs needs for `<nix/fetchurl.nix>`, refuses a lookup-path entry that names
a scheme, which reaches the same fetchers; `<...>` and a declaration's own `__nixPath` go through
it. Its `import`, `scopedImport` and `builtins` keep a file they reach in the scope. The global
names an evaluator gives a withheld builtin are shadowed, since a scope can add names but not take
them away.

`scopedImport` evaluates a file again on every import, and nixpkgs imports many of its files more
than once. So a file under nixpkgs or the repository's copy goes through a lazy mirror of its tree,
one `readDir` per directory and one value per file, which keeps what the evaluator's own import
cache would. On a nixpkgs evaluation it costs a few percent, where a scope without it costs half
again as much time and memory.

## Plain records, no module system

`shikumi.project` takes a plain attribute set, a flat set of small records, and returns it marked as
a declaration and otherwise unchanged, so the source position of every attribute survives to
serialization. There's no fixpoint, no merge order and no priority: what a user writes is what
Shikumi reads.

Splitting a declaration is plain `import` and `//`. Composition across projects is the manifest, so
Shikumi needs no aspects system of its own. This follows
[the Nix style guide](../guides/nix-style.md#the-module-system): a library's own settings are
plain schemas, and a module system reaches them through a thin adapter at the edge.

## Checking happens in Rust

The Nix side serializes and never decides. Every value goes to the checker as written, tagged with
what kind of value it was and with the position of every attribute, so a mistake Nix can still
represent becomes a finding rather than an evaluation error that would hide the others. Only what
Nix can't get past, such as a syntax error or a `throw`, stops a declaration's evaluation, and then
only that project's.

The checker checks each declaration against the declaration record and the repository's extension
schemas, then applies the rules across projects. It collects every finding with a stable code, the
field's path and its location.

## The vocabulary is data

`shikumi.lib.types` builds tagged attribute sets that serialize like any value, so a repository's
extension schema reaches the checker the same way its declarations do. The checker reads it into the
same type model its own declaration record is written in. It accepts only the public kinds, so a
repository can't name the type for a command line, which skips the checks that keep a string out of
the document. The reference page is generated from that model.

The trade-off is that no option types are declared to a module system, so an editor can't complete a
declaration from them. Emitting an editor schema from the vocabulary is a target.

## Positions

`builtins.unsafeGetAttrPos` gives the start of the attribute path that defined each attribute, the
same on CppNix, Determinate Nix and Lix. Serialization makes its file relative to the repository
root, so the document stays identical across worktrees. Where the evaluator has no position inside
the repository, as for list elements, attributes `builtins.mapAttrs` built and attributes nixpkgs'
`genAttrs` built, a finding is located at the nearest enclosing field.

## The diagnostic model

A finding has a stable code, a structured path, a location the checker supplies, an optional fix,
and related locations, such as the first declaration of a duplicated name. Findings are collected,
never thrown, and carried in the document as JSON. They're rendered as text the way rustc renders
errors: the code and the sentence, the file, line and column, the user's line with the field
underlined, and the fix.

## The module adapter

For a consumer that is a module system, NixOS, Home Manager or flake-parts, `shikumi.lib.modules`
declares `shikumi.projects` with an option type that takes one `shikumi.project` result per name and
hands back the same value. It has no merging and no schema; a second definition is the module
system's error, not a merge.

## One refusal

The checker decides what's wrong; the document carries it. `Registry::try_from` is the only way the
Rust side gets a registry, and it refuses a document with a diagnostic, an unknown field or another
version. Every Rust entry point goes through it, so each refuses the same declarations.

## Producing

The producer evaluates through [the context cache](context-cache.md), in three parts, each under its
own key: the plan, the catalog for each system, and the projects. A part the cache holds isn't
evaluated.

For a part that misses, the producer copies its keyed files into a private store and runs the host's
`nix-instantiate` on `produce.nix` in pure mode. It runs once to plan the composition, which reads
the manifest, names each project's declaration file and reads no declaration. Then it evaluates the
projects in batches, at least four for each core the process may use and none of more than 64
projects, as many at once as it has cores. Each answer is read through its schema on Rayon's pool as
it arrives, and the assembled declarations go to the checker.

One function builds every evaluation's command line:

- pure and restricted evaluation;
- the private store as the store evaluation reads, and `dummy://` as the one it would build in;
- import-from-derivation, `builtins.exec`, plugins and experimental features off;
- `nix-path` empty, and no configuration file;
- every frame of the trace in the plain format;
- no environment beyond the evaluator's own cache and temporary directories, and `/` as the working
  directory.

So a declaration reads its keyed files, the locked nixpkgs and nothing else. Every read of a build
output fails, since the `.drv` it would come from isn't in the store evaluation reads. It needs no
daemon and no experimental feature on any implementation.

## Isolation

A batch that fails names its project in the trace, by the frame `produce.nix` puts around every
evaluation of a declaration. That project gets the failure, and the projects before and after it are
evaluated again, without it, in batches of their own. A failure no frame names, such as an evaluator
that's killed, halves its batch until it's down to one project. Evaluation is pure and a failed
evaluator leaves nothing behind, so every project comes out as it would evaluated alone.

A focused composition is evaluated the same way, in rounds: the focused project, then the listed
projects its serialized `dependsOn` and toolchain imports name, and so on. So a failed dependency is
that project's finding and the focused project is still checked, each as the global composition
gives it. The catalog's evaluations reach no declaration, so a failure in one is the catalog's
wherever its frames lie.

The evaluator processes belong to the run. Each is started and reaped by one of the run's scoped
threads, no evaluation starts after an error, and Ctrl-C reaches them through the terminal's process
group.

A `shikumi` killed any other way leaves its running evaluators to finish their batch, at most 64
declarations, or their package set, and exit. A declaration that never terminates runs until it's
killed too. Tying each evaluator to its parent's death would take a hook run between fork and exec,
which makes the standard library fork the whole process rather than spawn the child: at 10000
projects that cost 2.4 s of CPU and 0.6 s of wall time per run.

## The catalog

The repository's catalog is the one place its packages come from, and neither it nor any declaration
touches a package set. The catalog names each package by its attribute path in the locked nixpkgs,
and a project picks packages by catalog name. So a package that differs from nixpkgs' comes only
from the catalog's overlay, where each entry carries its reason and release. A batch of declarations
evaluates no nixpkgs and costs what it does without a catalog.

The catalog's directory and systems are the manifest's to say, so the system never comes from the
host, and the plan names the catalog's file. The producer then evaluates the catalog once for each
system, as evaluations of their own at the front of the first round's queue, beside the projects'
batches.

Each imports the locked nixpkgs for that system with the catalog's `overrides` as its one overlay
and an explicit empty `config`. So no configuration or overlay of the host's is read, and the
evaluator's empty environment keeps nixpkgs' `NIXPKGS_ALLOW_*` variables out too. It resolves each
entry's path there. A path that names nothing, or a package that throws as it's read, resolves to no
package rather than failing the catalog.

It answers three things:

- the catalog's value, serialized like a declaration;
- which package each catalog name resolves to, by the package's `name`;
- for every package reachable from them through the propagation attributes, its `pname`, version,
  `meta.mainProgram` and what it propagates.

No `outPath` or `drvPath` is forced, so nothing is instantiated or built and the answer carries no
store path. A catalog that fails to evaluate is one finding at the catalog's file, and the checker
checks nothing against it.

## Toolchains and shells

A toolchain is defined under one project's `toolchains`, and another project imports it under
`project.imports`, naming the project that defines it. The import names its owner so a focused
composition can take that project with it from the declaration it has already read, the way it takes
a dependency, without reading the others to find who defines it.

The checker forms each shell's sources, a project or one of its toolchains, in one order: every
toolchain, by its project's name and then its own, then every project by name. That's every source
for the global composition, and the focused project, its toolchains and the ones it imports for a
focused one.

The order is the same either way, so a rule that keeps the first of two definitions keeps the same
one, and a focused composition reports a clash where the global one does. Since a toolchain is
shared by every project that uses it, a clash between the two lands on the project.

On that list the checker holds each variable to one definition, with no precedence between a
project's and a toolchain's and `PATH` reserved to the shell. It walks each system's propagation
graph breadth first from every pick, keeping the first package under each name, a `pname` or a
`mainProgram` alike, and refusing a different one.

## Toolchain context

The toolchain context is the store paths a backend or a shell needs from the catalog: each catalog
entry's package, for each system the manifest names, as the store path of its output. It's read
through the same `pkgs` and overlay the catalog's read uses.

It's the one step that forces a package's `outPath`, which computes the derivation's paths without
writing the `.drv`, building it or reading anything a build writes, since evaluation runs read-only.
A package nixpkgs refuses to evaluate, for its licence or a known vulnerability, has no path. It's
evaluated apart from the catalog's read, so such a package can't fail the read, and it's never part
of the registry document.

[The context cache](context-cache.md) keeps it per system, keyed by the catalog's directory. It's
the `shikumi.toolchain-context` record, version 1, unpublished while what its readers need is
settled: compiler, linker and builder paths, base environment and flags.

## No builds during evaluation

Nothing in the layer builds or reads a derivation output, and a declaration that reads one through
the evaluator is refused, with or without its string context.

## Cost

Composition and checking are linear in the size of the declarations.

- Global composition imports and serializes each declaration once, one visit per value and one
  position lookup per attribute. It first counts each top-level field up to a budget of 100000
  values and 32 levels, so a value that refers to itself or shares one value many times becomes a
  finding at that field rather than an endless walk.
- The checker visits each serialized value once. Across projects it sorts the manifest's directories
  once for overlaps, walks the dependency graph and each project's step graph once for loops, and
  keeps one map per name space for duplicates. Each project is checked on its own on Rayon's pool,
  and the findings keep name order.
- The rules on a shell are linear too: one lookup per package picked against the catalog's names,
  one map entry per variable, one map entry per toolchain, and, per system, one visit to each
  package reachable from the picks, since a package reached again is the same package.
- Reading the catalog is one evaluation of the pinned nixpkgs per system per run, whatever the
  number of projects or batches, and grows with the packages the catalog names and what they
  propagate.
- A focused composition reads only its project's closure through dependencies and imports.

Isolation keeps the evaluation linear, since a batch reads its declaration files without the
manifest and holds at most 64 projects.

- A failure a frame places in its project costs at most one batch and two evaluator starts of about
  twenty milliseconds. A project that evaluated is evaluated at most twice, once in the batch that
  failed after it and once in the batch of those before the failure.
- A failure no frame places halves its batch down to its project, so it costs about two batches and
  thirteen starts, and a project beside it is evaluated up to seven times.

Nothing per compile unit goes through Nix.

## Failure

A finding is data, and the producer exits with every finding. A declaration that fails to evaluate
is a finding too.

`failure.rs` reads the evaluator's error under `--show-trace`, which CppNix, Determinate Nix and Lix
print in one shape. It names the kind from the evaluator's message, and from the frame a `throw`
adds before reading a message the user wrote, so a thrown message can't pass for another kind. It
splits the frames by file into the user's, Shikumi's and everyone else's, such as nixpkgs' `lib`.

The finding sits at the innermost frame in the user's files, with the user's other frames as notes,
or at the project's file where the evaluator gives no position there, and the rest are hidden. The
layer forces every value a user wrote inside a frame of its own, so a failure inside that frame is
the user's even where the evaluator places it in Shikumi's code or nowhere.

A failure is a Shikumi bug only when it never passed through the user's files and Shikumi's own code
ran where it happened, outside every such frame or called from inside one. It's reported with
Shikumi's frames for the report.

Text that isn't valid UTF-8 fails only as it's written out, so its project is evaluated once more
with each string written under a frame that names its field. A message `failure.rs` doesn't
recognize keeps its kind unrecognized and the evaluator's words. A manifest that fails to evaluate
is the one finding, since it says where every project is.
