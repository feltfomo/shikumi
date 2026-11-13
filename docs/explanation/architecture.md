# Shikumi architecture

This page says how Shikumi is put together: who owns what, how a build and a shell entry flow, and
which invariants hold. [The capability page](../reference/capabilities.md) says what Shikumi provides.

Everything here is an accepted target unless it says it's current, and the sections marked **open**
are mechanisms still being chosen, each with what decides it. Five parts are current: the
repository's foundation (the gate, its checks in `tools/repo-check/`, and
[the benchmark harness](#the-benchmark-harness)); the base the core builds on (the path computation
of [derivation synthesis](#derivation-synthesis), both implementations of
[the store transport](#store-transport), and the re-addressing and rooting that
[early cutoff](#early-cutoff) and [roots](#caches-and-roots) rest on); the core's state and
execution (the per-user state database, the records, confirmation and push path of
[provenance](#provenance), and [execution](#execution): the action record, the dataflow scheduler,
both executors, the build trace and the Rust [language backend](#language-backends));
[the declaration layer](#the-declaration-layer)'s composition, catalog, checker, registry document
and toolchain context; and [the context cache](#context-cache) and [the lock](#lock) they're
evaluated through.

## Shape

Target structure:

```mermaid
graph LR
  decl["project declarations<br/>(Nix)"] --> compose["declaration layer<br/>shikumi.lib (Nix)"]
  lock["shikumi lock"] --> core
  compose -->|"registry document,<br/>toolchain context"| core["core<br/>shikumi (Rust)"]
  src["source tree"] --> backends["language backends<br/>(Rust, in the core)"]
  backends --> core
  core -->|".drv files, sources,<br/>build requests"| transport["store transport"]
  transport --> daemon["nix daemon<br/>CppNix / Determinate / Lix"]
  daemon --> store[("/nix/store")]
  core --> env["shells, verbs, hooks,<br/>services, formatting"]
```

There are two halves. The **declaration layer** is Nix and is small: it turns project declarations
into the registry document and a toolchain context. The **core** is one Rust binary, `shikumi`, and
does everything that scales with the size of the repository: unit discovery, `.drv` synthesis,
scheduling, early cutoff, caching, and the environment features.

Shikumi doesn't own the Nix daemon, the store, the evaluator or the compilers. It talks to the
daemon, runs the host's evaluator, and drives unmodified compilers.

## The declaration layer

The declaration layer turns a repository's project declarations into the registry document, which
the core reads, and into the toolchain context and shell environments. Its Nix half, `shikumi.lib` in
`nix/declarations/`, reads and serializes; its Rust half, the checker in `crates/registry/`, judges.
Composition, the catalog's reading of the locked nixpkgs, serialization, the checker, the module
adapter, the registry document and the toolchain context are current. Shell environments are a
target.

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

- **Owners.** `factory.nix` owns `shikumi.project`, which marks a plain record as a declaration and
  changes nothing else. `vocabulary.nix` owns `shikumi.lib.types`, whose constructors only build
  data. `serialize.nix` owns turning any value into a tagged tree with source positions.
  `compose.nix` owns the manifest and which declaration and catalog files a composition reads.
  `catalog.nix` owns the one package set: importing the locked nixpkgs for a system with the
  catalog's overlay, what evaluation can see of each package the catalog names, and the toolchain
  context. `layer.nix` wires the layer together once, for `default.nix`, which hands `shikumi.lib`
  to whoever imports the layer, and for `produce.nix`, which alone asks for the toolchain context.
  `call.nix` owns
  calling a file with the arguments it names. `forced.nix` owns the frame around every first forcing
  of a user's value. `produce.nix` owns the requests the
  producer can make and the frame that names a project in the evaluator's trace. `modules.nix` owns
  the module adapter. In the `shikumi-registry` crate, `check.rs` owns every judgement about a
  declaration and the catalog, `vocabulary.rs` owns what each type accepts and the one definition of
  each shape: the declaration record, the manifest's fields, the catalog's record and the field
  names they share. `document.rs` owns the document's types, which are those records' serde shape
  with their descriptions, its schema and the refusal, and the one definition of a shell's sources
  and of who claims a name, which the checker reads too. `layer.rs` owns what both halves name: each
  file the layer reads, the arguments it's offered, the fields read by name and the frames in a
  trace, written to `layer.json`, which the layer's Nix reads. `render.rs` owns the text form of
  findings, `failure.rs` owns reading an evaluator's error, the one place an evaluator's text is
  parsed, `evaluation.rs` owns the contract of each evaluation's answer, `produce/` owns the
  producer, which projects a composition holds and how they're evaluated, and the one function that
  builds every evaluation's command line, `context/` owns [the context cache](#context-cache),
  `toolchain.rs` owns the toolchain context's contract, and `view.rs` owns the viewer. The
  `shikumi-lock` crate owns [the lock](#lock), and the `shikumi-contract` crate the machinery every
  contract is written with: its name and version fields, checked strings, closed sets of names and
  the canonical JSON rendering. The `shikumi` crate in `crates/cli/` only parses arguments and lists
  subcommands.
- **Entry point.** `shikumi.lib` takes the nixpkgs source tree from whoever imports it.
  `shikumi.lib.compose { root; manifest; }` is pure: it gives the serialized manifest, each listed
  project's declaration file, the catalog's file and systems, and `read`, which serializes one
  project from its file without reading the manifest again, so a caller can evaluate each project
  apart. `shikumi.lib.catalog root { file; system; }` reads the catalog for one system. nix-unit
  tests call both directly, with no CLI.
- **One scope for everything a declaration reaches.** `scope.nix` owns what every user file is
  evaluated with: each declaration, manifest and catalog file, every file one of them imports, and
  nixpkgs, whose `lib` and package set a user file is handed and whose own importers take a user's
  path. Its `builtins` lacks those the layer table withholds: every builtin that reaches a fetcher,
  `getFlake`, `fetchTree`, `fetchGit`, `fetchTarball`, `fetchurl`, `fetchMercurial` and
  `fetchClosure`, whatever pure and restricted mode would make of a call, since Determinate Nix
  lets `getFlake` read any flake, commit or directory on the machine. Its `findFile`, which nixpkgs
  needs for `<nix/fetchurl.nix>`, refuses a lookup-path entry that names a scheme, which reaches
  the same fetchers; `<...>` and a declaration's own `__nixPath` go through it. Its `import`,
  `scopedImport` and `builtins` keep a file they reach in the scope, and the global names an
  evaluator gives a withheld builtin are shadowed, since a scope can add names but not take them
  away. `scopedImport` evaluates a file again on every import, and nixpkgs
  imports many of its files more than once, so a file under nixpkgs or the repository's copy goes
  through a lazy mirror of its tree, one `readDir` per directory and one value per file, which keeps
  what the evaluator's own import cache would: on a nixpkgs evaluation it costs a few percent, where
  a scope without it costs half again as much time and memory.
- **Plain records, no module system.** `shikumi.project` takes a plain attribute set, a flat set of
  small records, and returns it marked as a declaration and otherwise unchanged, so the source
  position of every attribute survives to serialization. There's no fixpoint, no merge order and no
  priority: what a user writes is what Shikumi reads.
  Splitting a declaration is plain `import` and `//`. Composition across projects is the manifest,
  so Shikumi needs no aspects system of its own. This follows
  [the Nix style guide](../reference/nix-style.md#the-module-system): a library's own settings are
  plain schemas, and a module system reaches them through a thin adapter at the edge.
- **Checking happens in Rust.** The Nix side serializes and never decides: every value goes to the
  checker as written, tagged with what kind of value it was and with the position of every
  attribute, so a mistake Nix can still represent becomes a finding rather than an evaluation error
  that would hide the others. Only what Nix can't get past, such as a syntax error or a `throw`,
  stops a declaration's evaluation, and then only that project's. The checker checks each
  declaration against the declaration record and the repository's extension schemas, then applies
  the rules across projects, and collects every finding with a stable code, the field's path and its
  location.
- **The vocabulary is data.** `shikumi.lib.types` builds tagged attribute sets that serialize like
  any value, so a repository's extension schema reaches the checker the same way its declarations
  do. The checker reads it into the same type model its own declaration record is written in, and
  accepts only the public kinds, so a repository can't name the type for a command line, which skips
  the checks that keep a string out of the document. The reference page is generated from that
  model. The trade-off is that no option types are declared to a module system, so an editor can't
  complete a declaration from them; emitting an editor schema from the vocabulary is a target.
- **Positions.** `builtins.unsafeGetAttrPos` gives the start of the attribute path that defined each
  attribute, the same on CppNix, Determinate Nix and Lix, and serialization makes its file relative
  to the repository root, so the document stays identical across worktrees. Where the evaluator has
  no position inside the repository, as for list elements, attributes `builtins.mapAttrs` built and
  attributes nixpkgs' `genAttrs` built, a finding is located at the nearest enclosing field.
- **The diagnostic model.** A finding has a stable code, a structured path, a location the checker
  supplies, an optional fix, and related locations, such as the first declaration of a duplicated
  name. Findings are collected, never thrown, carried in the document as JSON and rendered as text
  the way rustc renders errors: the code and the sentence, the file, line and column, the user's line
  with the field underlined, and the fix.
- **The module adapter.** For a consumer that is a module system, NixOS, Home Manager or
  flake-parts, `shikumi.lib.modules` declares `shikumi.projects` with an option type that takes one
  `shikumi.project` result per name and hands back the same value. It has no merging and no schema;
  a second definition is the module system's error, not a merge.
- **One refusal.** The checker decides what's wrong; the document carries it.
  `Registry::try_from` is the only way the Rust side gets a registry, and it refuses a document with
  a diagnostic, an unknown field or another version. Every Rust entry point goes through it, so each
  refuses the same declarations.
- **Producing.** The producer evaluates through [the context cache](#context-cache), in three
  parts, each under its own key: the plan, the catalog for each system, and the projects. A part
  the cache holds isn't evaluated. For a part that misses, the producer copies its keyed files into
  a private store and runs the host's `nix-instantiate` on `produce.nix` in pure mode: once to plan
  the composition, which reads the manifest, names each project's declaration file and reads no
  declaration, then the projects in batches, at least four for each core the process may use and
  none of more than 64 projects, as many at once as it has cores. Each answer is read through its
  schema on Rayon's pool as it arrives, and the assembled declarations go to the checker. One
  function builds every evaluation's command line: pure and restricted evaluation; the private
  store as the store evaluation reads and `dummy://` as the one it would build in;
  import-from-derivation, `builtins.exec`, plugins and experimental features off; `nix-path` empty;
  no configuration file; every frame of the trace in the plain format; no environment beyond the
  evaluator's own cache and temporary directories, and `/` as the working directory. So a
  declaration reads its keyed files, the locked nixpkgs and nothing else, and every read of a build
  output fails, since the `.drv` it would come from isn't in the store evaluation reads. It needs no
  daemon and no experimental feature on any implementation.
- **Isolation.** A batch that fails names its project in the trace, by the frame `produce.nix` puts
  around every evaluation of a declaration. That project gets the failure, and the projects before
  and after it are evaluated again, without it, in batches of their own. A failure no frame names,
  such as an evaluator that's killed, halves its batch until it's down to one project. Evaluation is
  pure and a failed evaluator leaves nothing behind, so every project comes out as it would
  evaluated alone. A focused composition is evaluated the same way, in rounds: the focused project,
  then the listed projects its serialized `dependsOn` and toolchain imports name, and so on, so a
  failed dependency is that project's finding and the focused project is still checked, each as the
  global composition gives it. The catalog's evaluations reach no declaration, so a failure in one
  is the catalog's wherever its frames lie. The evaluator processes belong to the run: each is
  started and reaped by one of the run's scoped threads, no evaluation starts after an error, and
  Ctrl-C reaches them through the terminal's process group. A `shikumi` killed any other way leaves
  its running evaluators to finish their batch, at most 64 declarations, or their package set, and
  exit, or, for a declaration that never terminates, to run until they're killed too. Tying each
  evaluator to its parent's death would take a hook run between fork and exec, which makes the
  standard library fork the whole process rather than spawn the child: at 10000 projects that cost
  2.4 s of CPU and 0.6 s of wall time per run.
- **The catalog.** The repository's catalog is the one place its packages come from, and neither it
  nor any declaration touches a package set: the catalog names each package by its attribute path in
  the locked nixpkgs, and a project picks packages by catalog name. So a package that differs from
  nixpkgs' comes only from the catalog's overlay, where each entry carries its reason and release,
  and a batch of declarations evaluates no nixpkgs and costs what it does without a catalog. The catalog's directory and systems are the
  manifest's to say, so the system never comes from the host, and the plan names the catalog's file.
  The producer then evaluates the catalog once for each system, as evaluations of their own at the
  front of the first round's queue, beside the projects' batches. Each imports the locked nixpkgs for
  that system with the catalog's `overrides` as its one overlay and an explicit empty `config`, so
  no configuration or overlay of the host's is read, and the evaluator's empty environment keeps
  nixpkgs' `NIXPKGS_ALLOW_*` variables out too. It resolves each entry's path there, and a path that
  names nothing, or a package that throws as it's read, resolves to no package rather than failing
  the catalog. It answers three things: the catalog's value, serialized like a declaration; which
  package each catalog name resolves to, by the package's `name`; and,
  for every package reachable from them through the propagation attributes, its `pname`, version,
  `meta.mainProgram` and what it propagates. No `outPath` or `drvPath` is forced, so nothing is
  instantiated or built and the answer carries no store path. A catalog that fails to evaluate is
  one finding at the catalog's file, and the checker checks nothing against it.
- **Toolchains and shells.** A toolchain is defined under one project's `toolchains`, and another
  project imports it under `project.imports`, naming the project that defines it. The import names
  its owner so a focused composition can take that project with it from the declaration it has
  already read, the way it takes a dependency, without reading the others to find who defines it.
  The checker forms each shell's sources, a project or one of its toolchains, in one order: every
  toolchain, by its project's name and then its own, then every project by name. That's every
  source for the global composition, and the focused project, its toolchains and the ones it imports
  for a focused one. The order is the same either way, so a rule that keeps the first of two
  definitions keeps the same one and a focused composition reports a clash where the global one
  does; and since a toolchain is shared by every project that uses it, a clash between the two lands
  on the project. On that list the checker holds each variable to one definition, with no
  precedence between a project's and a toolchain's and `PATH` reserved to the shell, and walks each
  system's propagation graph breadth first from every pick, keeping the first package under each
  name, a `pname` or a `mainProgram` alike, and refusing a different one.
- **Toolchain context.** The store paths a backend or a shell needs from the catalog: each catalog
  entry's package, for each system the manifest names, as the store path of its output, through the
  same `pkgs` and overlay the catalog's read uses. It's the one step that forces a package's
  `outPath`, which computes the derivation's paths without writing the `.drv`, building it or
  reading anything a build writes, since evaluation runs read-only. A package nixpkgs refuses to
  evaluate, for its licence or a known vulnerability, has no path. It's evaluated apart from the
  catalog's read, so such a package can't fail the read, and it's never part of the registry
  document. [The context cache](#context-cache) keeps it per system, keyed by the catalog's
  directory. It's the `shikumi.toolchain-context` record, version 1, unpublished while what its
  readers need, compiler, linker and builder paths, base environment and flags, is settled.
- **No builds during evaluation.** Nothing in the layer builds or reads a derivation output, and a
  declaration that reads one through the evaluator is refused, with or without its string context.
- **Cost.** Composition and checking are linear in the size of the declarations. Global composition
  imports and serializes each declaration once, one visit per value and one position lookup per
  attribute, after counting each top-level field up to a budget of 100000 values and 32 levels, so a
  value that refers to itself or shares one value many times becomes a finding at that field rather
  than an endless walk. The checker visits each serialized value once. Across projects it sorts the
  manifest's directories once for overlaps, walks the dependency graph and each project's step graph
  once for loops, and keeps one map per name space for duplicates. Each project is checked on its
  own on Rayon's pool, and the findings keep name order. The rules on a shell are linear too: one
  lookup per package picked against the catalog's names, one map entry per variable, one map entry
  per toolchain, and, per system, one visit to each package reachable from the picks, since a
  package reached again is the same package. Reading the catalog is one evaluation of the pinned
  nixpkgs per system per run, whatever the number of projects or batches, and grows with the
  packages the catalog names and what they propagate. A focused composition reads only its
  project's closure through dependencies and imports. Isolation keeps the evaluation linear, since a batch reads its
  declaration files without the manifest and holds at most 64 projects. A failure a frame places in
  its project costs at most one batch and two evaluator starts of about twenty milliseconds: a
  project that evaluated is evaluated at most twice, once in the batch that failed after it and once
  in the batch of those before the failure. A failure no frame places halves its batch down to its
  project, so it costs about two batches and thirteen starts, and a project beside it is evaluated
  up to seven times. Nothing per compile unit goes through Nix.
- **Failure.** A finding is data, and the producer exits with every finding. A declaration that
  fails to evaluate is a finding too. `failure.rs` reads the evaluator's error under `--show-trace`,
  which CppNix, Determinate Nix and Lix print in one shape: it names the kind from the evaluator's
  message, and from the frame a `throw` adds before reading a message the user wrote, so a thrown
  message can't pass for another kind. It splits the frames by file into the user's, Shikumi's and
  everyone else's, such as nixpkgs' `lib`. The finding sits at the innermost frame in the user's
  files, with the user's other frames as notes, or at the project's file where the evaluator gives
  no position there, and the rest are hidden. The layer forces every value a user wrote inside a
  frame of its own, so a failure inside that frame is the user's even where the evaluator places it
  in Shikumi's code or nowhere. A failure is a Shikumi bug only when it never passed through the
  user's files and Shikumi's own code ran where it happened, outside every such frame or called from
  inside one; it's reported with Shikumi's frames for the report. Text that isn't valid UTF-8 fails
  only as it's written out, so its project is evaluated once more with each string written under a
  frame that names its field. A message `failure.rs` doesn't recognize keeps its kind unrecognized
  and the evaluator's words. A manifest that fails to evaluate is the one finding, since it says
  where every project is.

## The core

One process per command. One Tokio runtime per process. CPU work such as hashing and scanning runs on
the data-parallel pool or the blocking pool and never on the runtime's workers. Every task belongs to
the command that started it and is cancelled with it; Ctrl-C stops outstanding builds through the
transport before the process exits.

**Current:** the engine, `shikumi-engine` in `crates/engine/`, owns a build's concurrency and
cancellation. One build-slot semaphore bounds how many units run at once, whichever executor runs
them; the daemon's `max-jobs` is counted per connection, so it never does. Each unit is a task in
one set owned by the build, so dropping the build's future aborts every unit: a sandboxed program
dies with its whole process tree, and the transport's connections close, which makes the daemon stop
their builds and drop their temporary roots. `interruptible` drops the build on Ctrl-C.

### Context cache

Current. The producer keeps what each part of a composition evaluated to, and the toolchain
context, under a key that covers everything the evaluation could read and everything that changes
how it evaluates. A hit skips the evaluator.

- **The evaluation reads only what the key hashed.** The keyed file set derives from `layer.rs`: the
  manifest, every tracked file named as a declaration or catalog file, and every tracked `.nix` file
  inside a listed project's directory or the catalog's. A file Git doesn't track, a symlink and
  anything behind one are left out. Each part is staged in a directory holding exactly its keyed
  files, as they were hashed, and a marker file whose value is the copy's root as a path, then
  put in a private store under Shikumi's cache directory, which holds only such copies, the
  layer and the locked nixpkgs. Each evaluation opens that store under a database of its own,
  loaded with `nix-store --load-db` and registering only its own copies, the layer and the locked
  nixpkgs, so every other path in the store is invalid to it. The evaluator enters each copy by
  `builtins.path` with the NAR hash the producer computed, which pure mode allows without reading
  anything else; naming another path the store holds is refused as it would be on an empty store.
  A read of anything the copy doesn't hold is a `not-keyed` finding naming the file, and a read pure mode refuses, of a
  file outside the repository, the clock, the host's system, the search path or a URL, is an
  `impure` finding.
- **The key** covers the evaluator's resolved program path and its size, mtime and inode, which name
  its implementation, version and build; every setting the producer pins, from the one table its
  command line is built from; the layer's and the locked nixpkgs' NAR hashes; each keyed file's
  path, digest and executable bit; and the request. The evaluator reads no configuration file:
  `NIX_CONF_DIR` names an empty directory and `NIX_USER_CONF_FILES` is empty, so the command line is
  all it's told. The host's system can't change a result, since pure mode takes
  `builtins.currentSystem` away and the manifest names every system the catalog is read for, and
  neither can the checkout's location, since a declaration sees only the copy.
- **Parts.** The plan's part is the manifest and every tracked file named as a declaration or
  catalog file, which is what it tests for; the catalog's is its directory; the projects' is the
  manifest and every project's and the catalog's directory. Editing a declaration misses the plan
  and the projects and keeps the catalog's read, the slowest evaluation of a run.
- **Cheap hits.** A stat cache per checkout keeps each keyed file's size, mtime, ctime, inode,
  device and mode beside its digest, so a run rehashes only files whose stat changed. The stat cache
  is `shikumi-stat`'s, which the Rust backend's sources use too. An entry whose mtime or ctime isn't
  strictly older than when the run that hashed its file began is racily clean and is hashed again:
  every write after that moment either changes the stat or leaves it in that run's tick, so an edit
  can't hide behind an unchanged stat, even one made between the run's read of a file and its write
  of the cache. That moment stays with the entry, whichever run writes the cache next, so a command
  that sees only part of the keyed set and keeps the rest never vouches for an entry it didn't hash.
  It's the time a file of the run's own took when its load wrote it beside the cache, never a file
  another run writes too, whose later write would move the moment past an edit this run hasn't
  seen. That file may be on another file system than the checkout: the rule rests on both taking
  their times from one clock, the kernel's, as local file systems do, and a network file system
  that stamps files from its server's clock can break it. Git judges an entry against when its
  index was
  written instead, and compares whole seconds and mtime alone unless built with `USE_NSEC` (Git
  2.56.1 `read-cache.c`, `is_racy_timestamp`), so a same-size rewrite in the tick Git read the file,
  with the index written a tick later, keeps a stale digest there; it can't here. A cache also holds
  the name of what derived its entries' extra values, the Rust backend's scan of a source, and one
  written by another reader, or another version of it, is read as empty. A hit costs one `git
  ls-files`, a stat per keyed file and a read of each part's entry; finding the keyed files is a
  lookup of each tracked `.nix` file's ancestors among the keyed directories, linear in the tracked
  files and their depth.
- **Where it lives.** Under `$XDG_CACHE_HOME/shikumi`, or `~/.cache/shikumi`, never in the checkout.
  Entries are keyed by content, so worktrees of one commit share them; a stat cache is one per
  checkout; a private store is one per evaluator, since each implementation keeps its own store
  database. Entries are bounded at 512 MiB and stat caches at 256, least recently read first. A
  store's keyed copies are collected once more than 8 have gathered, so each collection removes a
  few and no one run pays for many: a collection costs about a tenth of a second per thousand files
  the copies it deletes hold.
- **How runs share the cache.** A hit reads entries and waits on nothing. A miss holds the store's
  collection lock shared from before its first root until every copy it needs has landed. Each
  copy is rooted by a link of its own in the store's roots, but the link names a path that isn't
  valid until its copy lands, and a collection skips such a root; the copying evaluation's own
  temporary root ends when it exits. A collection holds that lock alone from before it reads the
  roots until it has deleted, so under the hold it either ends before the roots or starts after
  the copies, and finds every root valid. Every implementation takes the lock with `flock`, and a
  copying evaluation asks for a shared hold without waiting to write its temporary root, so a copy
  made under the hold proceeds and only a collection waits. A miss waits only for a collection
  already running.
- **When a collection starts.** Maintenance starts a collection only when it finds the lock free,
  so it doesn't queue a collection behind copies already in flight. It can't hand that lock to the
  collection, though, so a run whose shared hold comes in the moment between the test and the
  collection taking the lock makes the collection, and the end of the run that started it, wait
  for that run's copies.
- **Runs adding the same path take turns,** under one of a fixed set of locks taken in order. Lix
  checks a path's validity again after its own lock through its path-info cache, which keeps a
  negative answer for as long as `narinfo-cache-negative-ttl` once the process has looked the path
  up and missed, so two adds at once could each write the path, the second deleting the tree the
  first is reading.
- **What a run leaves.** Staging directories, evaluation databases, roots and every file written
  to be renamed into place are named for the process that made them, and maintenance removes those
  whose process is gone. A store no run has used for 30 days goes with its pins, its state and its
  twin, and a store with no mark yet, one another run has only just made, is kept.
- **Keyed copies are placed, not copied.** The staged tree of a part is its copy, already hashed
  from the bytes staging read. The producer makes it read-only with Nix's canonical mtime, renames
  it into the store, each part on Rayon's pool, and loads every registration into the store's
  database at once with `nix-store --load-db`, as each evaluation's own database is loaded. An
  evaluator copying it would read, hash and write every file again on one core while the miss
  waits. A path counts as there only when the store's database holds it as valid, since a valid
  path is never hashed again: a tree on disk at a path the database doesn't hold, which an
  interrupted collection or a cleaned database leaves, is deleted and the copy placed, as Nix's own
  add does. The layer and the locked nixpkgs are copied by an evaluation, which finds them already
  there after a store's first run.
- **Where the store's state lives.** Its database, roots and collection lock are under its own
  `nix/var/nix`, unless that would put the socket a copy hands its temporary root to past 104
  bytes, the most a socket address holds on macOS (108 on Linux): Lix 2.95 reaches a longer one
  through a helper whose failure it doesn't retry, so a copy that starts while a collection gets
  ready would fail; Lix 2.96 retries it. Then the state lives in a real directory of its own in the
  temporary directory, which only this user can write, recorded in the store and made again when
  the record names no such directory; when the temporary directory is cleaned, the next run starts
  on an empty database and copies again what it needs. The directory names its store and the
  process that made it, and goes with its store: a run that replaces it removes it, maintenance that
  forgets a store removes its state, and maintenance removes any such directory its store doesn't
  record once the process that made it is gone, which takes the state of a cache removed by hand.
- **The store's twin, for Lix.** Lix reads a `local?root=` store at its real location, so a
  declaration's `./.` is where the copy lies under the cache directory. An evaluator is asked once,
  by evaluating a copy's root marker, whether it does, and the answer is kept with its identity.
  For one that does, every evaluation runs against the store and against its twin at once, the
  twin's on a thread of the job's own, and the run starts half as many jobs at a time, so its
  evaluator processes still number its cores; the two answers are compared with the twin's root
  written as the store's. A batch whose answers differ is halved down to the
  project that differs, which is a `location` failure; a catalog or toolchain context read that
  differs fails for its system. Lix refuses a store under a symlink and resolves a symlinked store
  path to where it points, which pure mode then refuses, so the twin, `<cache>/twins/<id>/located`,
  is real directories of hard links to the store's files: a directory entry per file, once per copy,
  on the same filesystem. A copy is mirrored by one run at a time, under a lock of its own, so runs
  that start together don't each stage a tree of it; the next finds it there. Maintenance prunes
  each mirrored copy the store has let go.
- **A full disk is the disk's.** A write into the cache that finds no space, the copying
  evaluation's or the staging's, is reported as the cache's disk being full, naming the cache
  directory.
- **The document.** A composition's checked document is kept too, under every part's key and the
  `shikumi` program that checked it, so a hit reads one entry and builds no checker's model of the
  declarations.
- **No flake entry.** Evaluating a flake copies the whole source tree into the store on every miss.
  The layer has a plain entry point, and the lock's nixpkgs enters by its NAR hash: from the host's
  store when the tree is there, as it is once anything has fetched it, and fetched into the private
  store with `nix-prefetch-url` otherwise.

### Lock

Current. `shikumi.lock/` at a repository's root holds every input Shikumi fetches, by hash. It's
owned by the `shikumi-lock` crate, and the producer reads it as Git tracks it.

- **Layout.** `lock.json` names the contract and its version. Every other file is a shard holding
  the entries of one package of one ecosystem, `<ecosystem>/<package>.jsonl`, one JSON object per
  line, sorted. Two changes to different packages touch different files, so they merge without a
  conflict, and each line is one artifact a person finds with grep.
- **Entries.** An entry is tagged with its ecosystem, a closed set, and has that ecosystem's shape.
  The one ecosystem is `toolchain`: nixpkgs and nix-unit, each a tarball URL and its unpacked tree's
  NAR hash. An ecosystem added later is a new tag with a shape of its own and leaves every existing
  line as it is. Every line has to be written exactly as Shikumi writes it, so a lock has one
  spelling.
- **Writing.** `shikumi lock pin` writes a toolchain source's entry, fetching the tarball with the
  host's `nix-prefetch-url` to hash it unless the hash is given. Each file is written whole and
  renamed into place.
- **Reading.** A repository with no lock, or a lock that doesn't read, is refused before anything is
  evaluated, naming the file and line. The producer needs nixpkgs pinned; nix-unit is optional.
- **Cost.** Reading is linear in the entries, one pass over the tracked lock files.

### Language backends

A backend is a Rust component compiled into the core. There's no dynamic plugin ABI in the first
version. Each backend owns:

- **Discovery.** Finding units and their inputs. For C that's `clang-scan-deps` on the host with a
  two-level cache: explicit inputs, then the recorded discovered inputs, re-checked by content, the
  scheme ccache, Zig and Buck2 use. For Rust it's `cargo metadata` for crates, the resolved features
  and the lock, never `cargo build`. Rust's plan is cached the same way, keyed on every input
  Cargo's planning reads, checked by stat and then by content for what changed, so a no-op build
  starts no Cargo, and an input the key can't account for means a re-plan, never a hit. The
  sandboxed build checks the discovered inputs, so a stale cache entry fails loudly.
- **Actions.** For each stage, a unit's command, its declared inputs as content-addressed store paths,
  its toolchain context and its reproducibility flags (`-ffile-prefix-map`, `--remap-path-prefix`,
  `--remap-path-scope=all`, stable `-C metadata`, deterministic jar ordering).
- **IDE metadata.** `compile_commands.json`, `rust-project.json` or the JVM project model.

The cut points each backend uses are on [the capability page](../reference/capabilities.md#languages).

**Current:** the Rust backend, `shikumi-rust` in `crates/rust/`, and the program every Rust unit runs
under either executor, `shikumi-rust-builder` in `crates/rust-builder/`. The builder is an input of
every Rust unit, so it's built from its own files and libc alone, and a change elsewhere in Shikumi
leaves every unit's identity as it was.

- **Command.** `shikumi build` is `shikumi_rust::cli`: it limits the data-parallel pool before
  anything uses it, runs the process's one current-thread runtime, and plans, scans the sources
  and makes the plan from them while it reads the client's Nix configuration, since none of these
  needs the store. It connects to the local daemon beside them only when it already knows the
  build will ask the store: when the daemon's files can't be read here, when the plan cache can't
  answer, which it learns before Cargo starts, or when the scan hashes a source whose bytes
  changed, since its store path is then new. Any other build learns from the engine's
  [no-op guards](#caches-and-roots) whether it needs the store at all, and connects only when one
  fails. The engine then adds the sources the store lacks, builds, and roots what it built in the
  workspace's next generation before the build's hold goes, unless the newest generation already
  roots exactly that. Its trace runs from the command's start, so connecting, planning (the plan
  cache, or Cargo and rustc), scanning and adding sources, and rooting are spans beside the
  units'. The
  toolchain is a directory of links to store paths, one per name in `TOOLCHAIN_LINKS`, which the
  flake's `rust-toolchain` package makes and the `shikumi` package names.
- **Plan cache.** What Cargo and rustc printed for a plan is kept under `.shikumi/plans/` in the
  directory of the manifest it was asked about, one entry per selection, beside its key, so a
  build whose key holds starts neither. The key is every input Cargo 0.100.0's planning reads, as
  its source has them: the question (Shikumi's own program file, the toolchain's store paths,
  the selection, the manifest and the working directory), the caller's variables Cargo, rustc
  and the loader read (every `CARGO`, `RUST`, `GIT_`, `LD_` and `DYLD_` variable, `HOME`, `PATH`,
  `SDKROOT` and the Apple deployment targets), and the reads. The reads are each config file
  from the working directory up and in Cargo's home, with what they include; every manifest Cargo
  reads, from each path package's directory up to the root; the lock; the directories a member
  glob lists; and the files and directories Cargo tests to find a package's targets, Git's or
  not. Registry and git packages are keyed by the lock, which fixes their bytes. The question is
  compared whole, and each read is checked by its stat, then by its bytes or entries where the
  stat moved. A hit costs a stat per read, which grows with the inputs, and reading the entry,
  whose metadata and unit graph are parsed as a fresh plan's are, which grows with the units. The
  reads are found on every core, a level of manifests at a time, before Cargo starts, and seen
  again once it's done: one that
  changed in between, or in the tick the reading began, isn't kept, and after Cargo answers, every
  package and target it planned from has to be among the reads. What the key can't account for,
  such as a config's `paths` overrides, a build target, an `@file` in rustflags, a `**` member
  pattern or no home for Cargo, is planned every time, and the build says why. An entry is
  replaced whole by rename, and one of another format or for another program is a miss. A stale
  entry would name the wrong units, so the units' own builds don't make it safe; the key does.
- **Graph.** The units are the ones Cargo would build for the build's target selection, from the
  selection's own command asked for its unit graph (`--unit-graph`): `cargo build --workspace` by
  default, `cargo test --no-run` for `--tests`, `cargo build --all-targets` for `--all-targets`.
  `Selection` is the one definition of the three, which the command, the planner and the benchmark
  record read. The graph gives each unit's target, mode, profile, features and dependencies, as
  Cargo's own resolver gives them, a package used by build scripts and by the code built twice where
  Cargo would. Doctests, which rustdoc runs, aren't units. `cargo metadata` gives the packages'
  facts and `Cargo.lock` the registry checksums. The graph is an unstable Cargo output, read at
  version 1 and refused at any other. RUSTC_BOOTSTRAP appears in one place, the planning cargo,
  which always gets it, and no unit is ever given it. That cargo's rustc is the builder standing in
  for it without the variable, so the cfg Cargo resolves target-specific dependencies against is
  the one a stable build sees. The planning cargos and the rustc probes run side by side.
- **Sources.** A crates.io crate is a fixed-output derivation that downloads its `.crate` by its
  checksum, unpacked by a unit. Any other package is read from disk and added by content, laid out
  from the workspace's root, so a test's `CARGO_MANIFEST_DIR/../..` lands where it does in the
  checkout, and a checkout's location never reaches a unit. Its source holds what its units may
  read and nothing else Git doesn't track: the package's files Git tracks, less `target`, hidden
  entries and nested packages, and every existing file one of its Rust sources names, wherever it
  is. A scan of each source finds those, followed from the package's crate roots the way rustc
  reads them. A module declared without a body is looked for where rustc's rules put it from the
  file that declares it, read the way rustc reached that file: a crate root, a `mod.rs` or a
  `#[path]` file has its modules beside it, and any other `foo.rs` under `foo/` (rustc 1.99.0
  `rustc_expand/src/module.rs`). An `include!`, `include_str!` or `include_bytes!` of a literal
  path or of `concat!(env!("CARGO_MANIFEST_DIR"), ...)` names its file. The scan ignores `#[cfg]`,
  so it can name a module rustc skips, and keeps only files that exist; a file rustc can't reach,
  such as a scratch file beside a module's real place, stays out unless Git tracks it. A symlink is
  held as itself, and what it points at only if something else puts it there, so a tracked link to
  a file outside the package never brings the file. A package Git doesn't know holds every file in
  its directory, under the same rule for what a package leaves out; Git failing for any other
  reason inside a repository, a checkout it won't read for its owner or a corrupt index, stops the
  plan with Git's message rather than listing the directory.
- **What a unit is built from.** One source per package is cheaper to hash, add and bind than one
  per unit, but it holds more than any one unit reads, so a unit is reused for what it read rather
  than for its whole source. The builder writes, into a compile's output, the source files rustc's
  dep-info says it read, by whichever path rustc opened them: through the link, through the store
  path `CARGO_MANIFEST_DIR` names, or with `..` in either. A compile that read something its source
  can't name, a file outside the store or the source's own path through a variable whose value
  names it, as `env!("CARGO_MANIFEST_DIR")` does, depends on more than its files, so it records no
  reads and is found only by its own action. The backend gives the engine a
  [source-reads key](#early-cutoff) for each compile and build script run: everything its action
  names except the source. A README or
  `tests/` edit moves the source and every unit's action, and the library is found again by its
  reads; the integration test, whose reads include the edited file, builds, as under Cargo. A file a
  proc macro reads with plain file access isn't in dep-info, so, as under Cargo, a change to it
  alone doesn't rebuild the unit. A unit whose output names its source's store path, such as a test
  that builds in `CARGO_MANIFEST_DIR` to read its package's files when it runs, holds the whole
  source and is built again for any change to it, so what it finds at run time is the source as it
  is. macOS compiles read their source from the store, not through a link, so they record no reads
  and build again for any change to their package's source.
- **Hashing sources.** A source's files are hashed, and Rust sources scanned, only when their stat
  changes, through the [stat cache](#context-cache) in `.shikumi/sources/` under the workspace's
  root, and a source's NAR hash is kept by the digests of its files, so an unchanged source costs a
  stat per file. Every file streams from disk through a buffer, into its digest, the NAR's hash and
  the add, which holds each file to the digest it was keyed by and refuses one that changed since.
- **Units.** A library is a metadata unit and a codegen unit running the same rustc command, which
  the builder stops at the `.rmeta` for the metadata unit, so both give one crate hash. A library
  compiles against the metadata of every library it reaches; whatever links reads rlibs. A proc
  macro, a build script's compile and its run, and each workspace member's binaries, examples,
  tests and benches are units of their own, a test or bench as its harness. The owned sandbox runs a library's two units as [one process](#execution).
- **Flags.** `-C metadata` is a hash of the package's name, version, origin, features, compiler and
  its dependencies' hashes. On Linux rustc reads a package's source through a link the builder makes
  at `/build/source`, the same path under either executor and after every edit, since rustc hashes
  a source's path into its incremental session through the remapping. A unit's `CARGO_MANIFEST_DIR`
  is the package's directory in its source's store path, which is the same in every checkout of the
  same files and holds what a test reads of its package at run time, as the checkout does under
  Cargo. An edit moves it, so a session that read it through `env!` is checked against the next
  compile's environment with each source's store path compared by its name: rustc expands `env!`
  afresh in every session, so the new value reaches the compile. The link's path is remapped to the
  source's place relative to the workspace's root, with `--remap-path-scope=all`. Every link on
  Linux uses wild, on one thread: wild 0.11.0 on several gives a test binary's merged `.rodata` a
  different entry size from run to run.
- **Families.** A path package's compiles keep an incremental session, as Cargo's dev profile
  does, in the `rust-dev-incremental` family; registry and git packages, and everything on macOS,
  build in `rust-dev` without one. `RustFamily` is the one definition of the two. An incremental
  compile names its objects with a random suffix per invocation and lists them in the rlib's
  `lib.rmeta-link`, so the builder zeroes the suffix in both, in place: the canonical rlib is the
  output under either executor.
- **Build scripts** run under the builder, which records what they printed with their own output's
  path as a token, since a re-addressed output can't name its own path, and hands each dependent's
  script the `DEP_` variables Cargo would. A run is done again as Cargo does one again (Cargo
  0.100.0, `src/compiler/fingerprint/mod.rs`): when it printed `rerun-if` lines, its reads are the
  declared files, the files under a declared directory and the declared variables, and a declared
  path that's missing never holds, so it runs on every build; when it printed none, its reads are
  every file of its package's source. No run sees `shikumi build`'s own environment: a script's
  declared variables are what its action gives it, and what an executor sets itself, such as
  `HOME`. A declared variable the caller has set that nothing gives the run is named once in the
  build's output, by the crate whose script declared it, and never with its value. Variables
  projects and toolchains declare don't reach unit builds yet, a limit
  [the capability page](../reference/capabilities.md#what-a-unit-is-built-from) states. A run
  whose output names its source's store path, such as one handing
  dependents a header directory, holds the whole source, so it has no reads and runs again for any
  change to it.
- **rust-project.json** comes from a finished build: a member's crate roots are its files on disk,
  every other crate's are in the store, and each build script's `OUT_DIR`, cfgs and variables and
  each proc macro's library come from the build's outputs.

### Rust below the crate

Dev builds reuse work inside a crate through seeded incremental state, on plain stable rustc,
Linux first. Each crate builds with Cargo's codegen-unit count and links with wild. There's no codegen
driver.

- **Warm state is trusted input.** A unit starts from a session of an earlier compile, which changes
  how fast it builds. rustc doesn't verify its incremental cache, so a wrong session can change what
  it produces. Only Shikumi produces sessions, and a store snapshot is shareable only when a
  sandboxed build produced it from an empty start; one a seeded build wrote is local. Warm state
  never crosses into a unit's declared inputs, so it never changes a unit's identity.
- **Output families.** Confirmation is within an output family: builds with the same flags,
  incremental mode included, compared by bytes. Both executors give the same bytes for the same
  action from the same start: an unseeded owned run and a derivation agree byte for byte, and the
  conformance checks compare those. A seeded run doesn't start from the same place. After an edit,
  rustc reuses objects and metadata from the session, so the seeded output is deterministic for its
  snapshot but usually differs from what a build from an empty start gives: reused objects keep the
  previous source's line-table checksums, and metadata can order records differently, as Cargo's
  own incremental output does. A seeded output therefore stays asserted and local. It stops being
  used when its unit's next unseeded build or a confirmation in its family replaces it: a mismatch
  points the action index at the built output, as any mismatch does, and an asserted output never
  takes a built one's place there. Families don't confirm each other, CI's non-incremental release
  build included, and a shared cache keys its entries by family; above opt-level 0, warm and cold
  builds also differ because of rustc's incremental ThinLTO. CI and the push path build cold under
  the sandbox, so shared caches hold only built outputs.
- **Finding a session.** A session is keyed by the crate's identity plus the toolchain's store
  path, the target, the output family's flags, the resolved features and cfgs, and the environment
  variables the crate's dep-info says it read. A different value for any of them is a miss. The
  key names each input by its unit rather than its store path, so an edit doesn't move it; the
  environment reads are recorded with a session and checked against the build's own before it's
  seeded.
- **Lifecycle.** Each build seeds into its own scratch directory and never writes into a snapshot.
  A worktree keeps its own latest session per key, under its per-worktree root directory and a lock
  per key, and seeds from that first; the next build takes it by rename, so no copy sits on the
  waiting path. The store snapshot is the fallback when the worktree has none: a first build, or a
  build whose own session didn't check out. A build that didn't start from its worktree's own
  session publishes the one it leaves as a store snapshot: it's added to the store, which is
  atomic, and then recorded in [the state database](#caches-and-roots) inside a transaction, off
  the units' waiting path. Two concurrent builds of one crate each publish a complete snapshot or
  nothing; whichever records last is the one other worktrees fall back to. A half-written snapshot
  can't be published, because it's only added once the build has finished. A worktree's
  generations root, beside its outputs, the snapshot each unit published last, until the unit
  publishes another or leaves the plan, so a build seeded from its own sessions, which publishes
  none, keeps the ones it has. Once no worktree roots a snapshot and the store collects, a new
  checkout starts empty.
- **However a run ends.** A run holds the session it took as hard links until it finishes, since
  rustc replaces a session's files rather than writing them. A run that fails, a run a sibling's
  failure or a dropped build stopped, and a run whose process was killed all give it back to the
  worktree, at once, when the build ends, or at the next build. Each run owns its scratch through a
  lock held as long as it runs, which the kernel releases when its process ends; a run is taken back
  only once its lock is free, whatever pid namespace its process was in. A build joins its warm work
  before it returns, failed or not. Warm state is a cache: anything that goes wrong with it, a slot
  that doesn't check out included, is a warning, and the unit runs unseeded.
- **Bounds.** A worktree's sessions go with its root directory, and only the latest per key is
  kept. After each build that ran a unit, a slot nothing took, copied or kept in seven days goes,
  and past 8192 slots the ones used longest ago go too; no one build's size sets the bound, so
  selections of different sizes keep each other's sessions. A build that ran nothing kept no
  slot, so it leaves the bound, and its stat of every slot, to the next build that runs one.
- **Integrity.** A store snapshot is a content-addressed store path, so one that changed doesn't
  match the path it's looked up by, and the NAR it's restored from is held to the hash the store
  recorded; substitution from a cache verifies its hash. A worktree's own session has no store path,
  so a digest is recorded when it's kept and checked before it's seeded, and a mismatch is a miss.
  rustc itself doesn't verify the session it's given, so these checks are the only integrity there
  is.
- **A stopped compile.** A metadata unit run alone stops rustc at its `.rmeta`, which leaves its
  session unfinished, so the next run seeds from the last finished one. It's seeded from a copy of
  its worktree's session, never by taking it, and keeps and publishes nothing.
- **macOS.** Seeding needs the session at a fixed path, which only the Linux sandbox gives. macOS has
  no mechanism for one, so it builds Rust per crate without incremental state and reports seeding as
  not supported.
- **Cutoff by fingerprint.** Byte-identical outputs aren't the only cutoff signal. The JVM backend can
  key downstream compiles on an ABI jar's hash, and upstream rustc's planned public-API hash keys
  dependents on the interface. The core keeps one memo table for these. Its entries are owned by the
  backend that defines the fingerprint, and each carries the backend's **load-compatibility
  condition**: when a reused output is still accepted by whatever consumes it. Reused outputs are
  asserted under the provenance rule.
  - Across crates, Rust reuse is off. rustc records each dependency's crate hash (SVH) in a
    dependent's metadata and refuses a dependent built against a different one. Reuse turns on only
    once rustc records the public-API hash there instead. The failing case is run to confirm the
    check before anything relies on it.
  - [Early cutoff](#early-cutoff)'s re-addressing is the case where the fingerprint is the output's
    own bytes.

**Current:** seeding, in `crates/engine/src/warm.rs` for the engine's side and the Rust backend's
`SessionKey` for the key. The builder leaves a compile's session pruned to its newest finished one,
with its lock file and the environment it read. A worktree's sessions are in
`.shikumi/roots/sessions/` beside its root generations. The store snapshots are the state database's
`snapshots` table, and a build roots its units' last ones in its generation.

### Derivation synthesis

The core writes ATerm `.drv` files itself and computes their paths. It never asks the evaluator to
generate per-unit derivations. A one-file edit writes O(affected units) `.drv` files.

- Unit derivations are input-addressed. Their `inputSrcs` are content-addressed store paths only:
  sources, and the re-addressed outputs of upstream units. Their `inputDrvs` are the toolchain context
  derivations, which rarely change.
- Unit builders aren't stdenv. stdenv derives `-frandom-seed` from `$out`, so it changes on every
  edit, and its setup cost adds to the overhead of every derivation. Shikumi ships minimal builders of
  its own.
- **Invariant:** the computed `.drv` path matches what each implementation computes, bit for bit. A
  conformance test against CppNix, Determinate Nix and Lix guards it.

**Current:** the `shikumi-derivation` crate, in `crates/derivation/`, is the one place Shikumi
computes a store path. It models input-addressed and fixed-output derivations, writes their ATerm,
and computes the hash modulo, the output paths, fixed-output paths (flat and recursive sha256) and the
`.drv` file's text-addressed path. It also serializes NARs and computes the content-addressed path of
a source from its NAR hash, name and references, refusing a self-reference. The store transport and
the conformance harness take paths from it and never derive one. The `conformance-*` gate checks
compare it with CppNix 2.35.3, Determinate Nix 3.24.2 and Lix 2.95.4 and 2.96.0, each in a NixOS VM,
as [the capability page](../reference/capabilities.md#store-conformance) lists.

It refuses what not every implementation handles the same way: environment variable `__json`, which
CppNix reserves for structured attributes; a system string holding a quote or a backslash, which
every implementation writes into the `.drv` unescaped; and a NUL byte anywhere a builder would see
it, which Lix refuses to build and CppNix cuts short.

### Early cutoff

Lix removed content-addressed derivations, and CppNix and Determinate Nix still mark them
experimental, so Shikumi does early cutoff itself.

1. A unit builds.
2. The core reads its NAR hash and references from the daemon and computes the content-addressed path
   for those bytes locally, with the same conformance-tested path code. If that path is already
   valid, nothing is transferred. Only new bytes are copied in, which is exactly when the downstream
   rebuild costs more anyway.
3. Downstream units name that path. Identical bytes give an identical downstream `.drv`, whose output
   is already valid, so nothing rebuilds.

Cutoff is only as good as the backends' reproducibility, so every backend has a determinism check
that builds a unit twice in separate sandboxes and compares the bytes.

**Current:** step 2 is `readdress` in the `shikumi-outputs` crate, in `crates/outputs/`, the one owner
of re-addressing. It works over either transport: one path-info query and one validity query for a
whole batch, then one add carrying only the NARs whose address isn't valid, each streamed from the
daemon back into it. It reports the NAR bytes it sent per output, so a cutoff is measured rather than
assumed. The conformance checks build a unit, re-address it, rebuild it with a changed derivation and
the same bytes, and check that the second re-add sent nothing and the dependent's `.drv` and output
were already there; a changed output has to give a new dependent. The derivation executor
re-addresses every unit it builds; the owned sandbox adds its outputs at their content-addressed path
directly.

**No self-references.** A content-addressed source path can't reference itself, so a re-addressed
unit output must contain no reference to its own store path. `readdress` refuses such an output
before adding anything, naming it. Each backend's determinism check also
scans the output for its own path. Units whose output has to reference itself, such as a shared
library with a RUNPATH to itself or a wrapper script, are leaves that aren't re-addressed. They need
no cutoff, because nothing in the graph depends on their bytes.

**Dataflow, not barriers.** A downstream `.drv` can only be written once its inputs are re-addressed,
so the scheduler starts each unit as soon as its own inputs are ready, never waiting for a level of
the graph. The latency floor of an edit is then the depth of the edited path times one step's
overhead: the derivation's fixed cost, the re-add, and a validity query. That floor is measured as a
curve over depth.

**Current:** a backend hands the engine a plan, its units and which units each reads, and the
paths its units read that none of them makes, such as packages' sources, and makes a unit's action
once the engine gives it the outputs of the unit's inputs. A build then runs in three steps:

1. The walk goes through the plan a wave at a time: the units whose inputs the action index
   already names have their actions and derivations made side by side on the data-parallel pool,
   and the wave is looked up in the index in one read.
2. For a build that roots its outputs in a worktree, the [no-op guards](#caches-and-roots), which
   read files and nothing of the store's: when they hold, every unit is reused and the store is
   never opened. Otherwise one hold over the plan's inputs, everything the walk found, and the
   manifests and snapshots the worktree's generations name, which is one batched query; the
   inputs it found missing are added or built before any unit runs. A unit whose output is still
   valid, with all its inputs valid too, is reused, and a no-op roots from that answer without
   asking again.
3. The rest run as dataflow, each unit a task that starts once its own inputs are done. It looks
   itself up again first, since an input it waited for may have given the bytes it had before, which
   is early cutoff, and takes a build slot only to run.

Every lookup has a second place to look. A unit whose action exposes more source than its program
reads, as a compile is given its package's whole source, has a source-reads key from its backend:
everything the action names but the source. Each run of it records what it read, in the backend's
words, in the state database's source-reads index under that key, beside its output. A lookup the
action index misses takes the newest record under the key whose reads the backend says still hold,
and its output is held and reused like an index hit, though it stands for an action no sandbox ran,
so what the build runs on it is asserted, as [provenance](#provenance) says. The record stands for
any action with the same key and the same reads, which is sound while the program's output depends
only on what it read, so a backend records none for a run whose output depends on more: one that
refers to the source it was given, or that read something its backend can't name in the source. An
asserted output never replaces a built one for the same reads, as in the action index. Reusing a
record refreshes it, so a record goes when it's been neither recorded nor reused for the expiry, or
when a build finds its output gone; a key keeps only its newest few sets of reads.

A pair's two units are found through their reads only together. Their outputs have to come from
one compile, since whatever reads the metadata unit's output and whatever links the codegen unit's
must see one crate hash, and a record for one unit says nothing of the other. So the walk takes a
source-reads hit for either only when the other has a hit too and the files the metadata unit's
output holds are the same in the codegen unit's, and the hold reuses it only beside its partner;
otherwise both run from this build's actions, fused in the owned sandbox. A paired unit's own
lookup, once it's a task, takes only the action index, which names this build's own action.

### Provenance

Some mechanisms put an output in front of a consumer without a Nix sandbox having produced it from the
unit's declared inputs: warm state, reuse through the fingerprint memo, and Shikumi running the
compiler itself. Nix can't tell such an output from a real one, because an input-addressed path is
accepted from whoever registers it first, and a binary cache then hands it to everyone.

So every output carries a provenance, owned by the core:

- **Built:** a sandboxed derivation produced it from its declared inputs.
- **Asserted:** Shikumi produced or reused it some other way.

An asserted output is local only. It's never pushed to a shared cache, and never re-addressed into a
downstream input that gets pushed, until a sandboxed build confirms its bytes. The push path enforces
that. CI and the push path build cold under the sandbox, so shared caches hold only built outputs. On
a developer machine, asserted outputs are bounded by a periodic cold rebuild of the units they cover.

An output a sandbox built from an asserted input rests on unconfirmed bytes, so it's recorded asserted
too. Whoever produces an output records it before registering it in the store, since a valid output
without a record is one the push path can't vouch for.

Reuse through the [source-reads index](#early-cutoff) is reuse through a fingerprint memo: the
output found stands for the unit's action without a sandbox having run that action. A build treats
such a hit as asserted for that use, whichever executor runs it: every unit it builds on the hit,
directly or through other units, is recorded asserted, so the push path refuses it, since a cold
build of the same inputs could give the unit, and so its dependents, other bytes. The found
output's own record stays what its own action earned, and the use isn't kept past the build: the
next build that takes the same hit treats it the same way, and one that finds the unit by its own
action, which a derivation of that action records, needs no hit at all.

**Current:** the records and the refusal.

- **Records.** Each output's provenance, the NAR hash it had, the output family it was produced in
  and its non-redistributable mark are a row in [the state database](#caches-and-roots), owned by
  `shikumi-state` in `crates/state/`. A record only moves towards built and towards marked, and
  built bytes vouch for an asserted record only in its own family, even when a merge brings them.
  Re-addressing carries an output's record to its content-addressed path.
- **Confirmation.** The engine builds the action that asserted an output as its derivation, in the
  action's own family, and compares the bytes with the record before re-adding them. The same bytes
  make the output built; other bytes leave it asserted and point the action index at the built
  output; an action in another family is refused before anything is built.
- **The push path**, `shikumi-push` in `crates/push/`, is the one way to a shared cache. It walks the
  runtime closure of what it pushes and the direct inputs of the derivations that built it, and
  refuses, uploading nothing, when a pushed path has no record, when anything it reached is asserted,
  or when the cache is public and anything is marked. A path without a record that it only reached,
  such as a toolchain, passes. It uploads to a local file binary cache, through the same writer the
  CLI transport adds sources with; substitution and signing are targets.

### Execution

Two executors run the same action records, and a backend never knows which executor ran an action.
An action is a unit's program with its arguments and environment, its declared inputs as store
paths, the output family its flags put it in, and whether it compiles or links; it writes one output,
`out`. It defines its own derivation, and that derivation's path is the action's identity, which the
action index keys on.

| Executor | Runs | Its outputs |
| --- | --- | --- |
| The owned sandbox | the developer's edit loop | asserted |
| One derivation per unit, over the daemon socket | confirmation of asserted outputs, CI, the push path, remote builders | built |

- **The owned sandbox.** Shikumi runs the program itself in an unprivileged namespace sandbox and
  adds the output to the store by content, and seeds a unit's warm state there, as
  [Rust below the crate](#rust-below-the-crate) describes.
- **Its invariant:** a unit sees only its declared inputs, and nothing a run does reaches the next
  run in its slot. On Linux each run gets its own user, PID, network, IPC and UTS namespaces and a
  session keyring of its own, and the program has no capability over its slot's namespaces. Its
  store view holds exactly its declared closure, every mount below each input included, bound
  read-only, an input that's a link shown as that link, and listing the store shows only that
  closure. Its `/build` is a fresh tmpfs, the
  slot's root is read-only to it, and what it left in the store view beside its output, the view's
  mode, times, attributes and flags included, is put back before the next run. Its output is taken
  out of the view whatever permissions it left on it, and read as a daemon reads a builder's.
  Descriptors it would inherit are closed at its exec, and its PID namespace dies with it, so
  nothing it forked outlives it.
- **What a program can still touch.** The store view is a writable directory its program owns, so
  from a mount namespace of its own, where an input's mountpoint is no mountpoint, the program can
  remove or rename that mountpoint, which takes the bind away from the slot's namespaces too, and
  rename any directory above an input as it is. After a run the slot looks up each such bind the
  run made and checks it's still its bind of its source, and does the same for every one it kept
  if it heard a change; when one isn't, the slot starts again with new namespaces and an emptied
  view.
- **Hearing a change.** The slot's process watches every directory above a bind a program could
  reach for an entry renamed or removed, and its own namespace for a mount leaving. Where the
  watch can't be had, it looks every bind up after every run, and at a user's inotify limit the
  build says which setting to raise.
- **Trees a program wrote.** Whatever Shikumi removes, copies or takes out of such a tree, it walks
  by descriptor without following a link, so a link the program swapped in leads nowhere. Shikumi
  removes the trees it made itself the same way, apart from the Rust builder's own incremental
  sessions, which it prunes with std's remover because it's built from its own files and libc
  alone. The gate's `lint-removal` check holds both.
- **Build slots.** A slot keeps one user namespace and two mount namespaces in it for its build:
  the run namespace a program runs in, and beside it a control namespace where every host path
  still resolves, which makes the binds the run namespace sees. Between runs the slot changes the
  store view by the difference in binds, so a path the last run had and this one doesn't is gone.
  The slot's process is the init of a PID namespace of its own, so every process its runs start is
  ended with it, whatever it did to itself, and it dies with Shikumi's process. So a slot ends with
  its build however the build ends, the engine killed outright included, and its view goes only
  once its processes have. A run that fails to set up ends its slot at once. It needs Linux 5.12
  or later. macOS has no per-unit sandbox, since no Seatbelt profile provides one, so there every
  unit runs as a derivation.
- **Why slots.** Every per-path bind takes the kernel's global mount lock, so binding a run's whole
  closure for every run would serialize every slot's setup on its reach. A slot takes the lock only
  for what changed between its runs. The engine hands it a unit's closure as its entries, the
  difference from the closure the slot's last run had, which it finds by comparing the two in
  order, a path at a time; the slot works out the run from that difference alone, and refuses one
  handed against any run but its last. Clearing what the last run left in the view still reads
  each name there, about 213 ns a name on btrfs, since that listing is what finds anything a run
  left: a watch could say where to look, but then what the next run sees would rest on the watch
  having heard every change.
- **What the program sees** is what a daemon's Linux sandbox shows the action's derivation's
  builder: the same arguments and environment with the output at the derivation's own output path,
  `/build` as its working directory, uid 1000 and gid 100, `localhost`, and the daemon's `/etc`
  files. Its supplementary groups are the one difference: a daemon's builder has none, and an
  unprivileged sandbox can't drop its caller's, since mapping a group needs `setgroups` denied.
  The jobserver in `CARGO_MAKEFLAGS` is the other, which decides how many threads a program runs,
  never what it writes. The model is one definition in `shikumi-action`, read from CppNix 2.35.3 and
  Lix 2.95.4 and 2.96.0. The conformance checks compare what a program sees under both executors on every
  implementation.
- **Availability.** Unprivileged user namespaces aren't everywhere. Ubuntu 24.04 and later restrict
  them through AppArmor by default (`kernel.apparmor_restrict_unprivileged_userns = 1`; 23.10
  shipped it at 0): the namespace is made, but every capability in it is denied. Debian's
  `kernel.unprivileged_userns_clone = 0` and `user.max_user_namespaces = 0` refuse the namespace
  itself. So the engine probes before it relies on the sandbox, by setting one up the way every run
  does. When it can't start, every unit runs as a derivation, and the engine says which setting
  stopped it and what would lift it, or, when the probe failed before any namespace was tried, that
  no setting is to blame.
- **One derivation per unit** is the sandboxed build that makes an output built, and the only kind a
  shared cache or a remote builder sees. Its output is built unless one of its inputs is asserted.
  Batched derivations aren't built.
- **Transport.** Both go through the worker protocol over the local daemon's socket by default. The
  CLI is the conformance oracle. The owned sandbox binds its inputs from this machine's store, so it
  runs against a local daemon only.

**Current:** the action record is `shikumi-action` in `crates/action/`, the sandbox
`shikumi-sandbox` in `crates/sandbox/`, the walk every tree removal and copy-out takes
`shikumi-tree` in `crates/tree/`, and the scheduler, both executors and confirmation
`shikumi-engine` in `crates/engine/`. An owned unit's dependents bind its output from where it was
written while an adder beside the schedule records it and adds it to the store, so no unit waits for
the store or the database's commit. An output is hashed and scanned for references as it streams
from its run directory through a buffer, and streamed from there again to the store, so no output is
ever whole in memory. A large output's read runs ahead of its hash. Every build can record a
[trace](#contracts) of where its time went.

A run's directory goes once its output is in the store, unless a unit holding a slot leases it. A
unit leases its inputs still staged only once it holds its slot, and binds the rest from the store,
as it does any input another build made; a unit that's ready but waiting for a slot leases
nothing. The room is given back only once the directories it covered have gone. So a build's run
directories hold, at any moment:

- the outputs waiting for the store, within the build's room for waiting outputs;
- one written output per slot whose unit waits for room;
- the outputs the store has taken that a unit holding a slot leased while they waited. Each was
  among the first two when its unit took its slot, and goes when the last unit leasing it ends, so
  this is never more than the inputs of the units holding slots.

However many readers an output has, and however long they wait to start, its directory doesn't
wait for them. Each path's references are asked of the store once, by whichever unit needs them
first, and kept; a unit's closure is walked over them from its inputs when it starts, with units
walking side by side.

Each engine's run directories, slot views and jobservers are in a directory of its own in the work
directory, named for that engine alone, since a pid is reused and repeats across PID namespaces. A
lock beside it is held while anything of the engine's may write there. The directory and its lock
go when the engine ends, and the next engine to start removes those of every engine whose lock it
can take, one that was killed among them.

**Fused pairs.** A backend can pair a metadata unit with its codegen unit when the codegen unit's
program writes, part way through, exactly what the metadata unit's would. The owned sandbox then
runs the pair as one process: the metadata unit is done once the program says its file is written,
which is copied out while the process goes on, and its dependents start then. The engine checks every
pair once, with the plan: a codegen unit may read only what its metadata unit reads, never its
metadata unit's own output. The pair's two tasks start together and settle which runs. When both
have to, the codegen unit's task runs the process and holds its one build slot until the process
exits, so dropping the build stops the process whichever unit is done. When one side's output is
reused, the other runs alone, and the trace says for every unit whether it ran fused. One derivation
per unit always runs the two apart, and an asserted metadata output is confirmed on its own bytes.

**One jobserver.** The owned sandbox's programs and their threads share one pool of tokens, a token
per core, as Cargo and its rustc processes share theirs. Each program takes a token before it starts
and rustc takes one for each codegen thread beyond its own. The pool is a named FIFO, GNU make's
`fifo:` jobserver, bound into every run and named in `CARGO_MAKEFLAGS`. It's the engine's: builds
and confirmations running on it at once share one pool, which goes once none of them holds it, so a
token a killed program took with it is lost only to the work that ran beside that program.

A daemon's builder isn't given the pool, and the Rust builder makes one from `NIX_BUILD_CORES`
there instead. The engine tells a daemon on this machine what that says with each build, the
machine's cores split over the engine's slots as the owned sandbox splits them, and at least one,
through the worker protocol's `SetOptions` or the CLI's `--cores`. The daemon puts it in the
builder's environment and never in the derivation, so nothing machine-specific reaches a
derivation's hash. A confirmation takes a build slot as a unit does and, on an engine with the owned
sandbox, a token for each core its derivation is told, so whatever one engine runs side by side
stays within the machine's cores, whichever executor runs it. A daemon left at `cores = 0`, which
hands every build the whole machine, sees the same bound. More slots than cores are the one way past
it: each unit is still told one core.

`SetOptions` sets every field it carries, with nothing that keeps the daemon's own value, so its
other fields are what the client's Nix configuration says, read through the host's `nix` as Nix's
own client sends them. A daemon reached over `ssh-ng` builds on its own machine, whose cores this
machine's count says nothing about, so its builds are told nothing, and its own `cores` and every
other setting decide.

The choice rests on the overhead fixture's numbers. The owned sandbox adds 0.64 to 0.90 ms per unit and
1.2 to 1.8 ms per graph level, against 33 to 75 ms per level for one derivation per unit. The rest of
the gap on an edit to a crate many others depend on is pipelining, which fused pairs give: a crate's
dependents start on its metadata while its codegen runs.

### Store transport

All daemon access goes through one trait, `StoreTransport` in `crates/transport/`, with two
implementations; the trait and both are current. Every operation takes a batch and is async, so one
runtime can drive builds, queries and adds side by side: adding `.drv` files, adding
content-addressed sources, building outputs, querying validity and path info, and registering roots.
Reading a valid path's NAR is the one per-path operation, because both the CLI and the protocol
stream one NAR at a time. A NAR is streamed both ways, so memory holds what's in flight rather than
the batch, and a NAR reader opens nothing until it's read, so a batch of them holds one connection at
a time. A NAR read from the store is held to the size and hash the daemon recorded, hashed a batch at
a time on the data-parallel pool rather than on the runtime's thread that reads it.

- **Worker protocol.** `WorkerStore`, over the local daemon's unix socket or `ssh-ng`, which runs
  `nix-daemon --stdio` on the far side as Nix's own client does. It offers protocol 1.37 and speaks
  what the daemon answers: 1.37 with CppNix and Determinate Nix, and 1.35 with Lix, which froze the
  protocol at the Nix 2.18 level. It's how the core talks to the daemon.
  - `.drv` files and sources go in one `AddMultipleToStore` stream per batch, references first, each
    with its content address, so the daemon re-derives every path it's sent. While one source's NAR
    streams, the next ones are opened, so a batch of small re-added outputs doesn't pay a round trip
    each in series. Validity and builds
    are one request per batch. Path info has no batched request, so a batch's requests are written
    back to back while the replies are read. A large batch of either is split across the
    connections the pool has open, and onto new ones only when it's large enough to win back their
    handshakes, which an edit's few hundred paths never are. Each cost grows linearly with its
    batch.
  - It owns its connections: two bounded pools of long-lived ones, one for operations and one for
    NAR reads, so an add whose sources are NARs read from the same store can't wait on itself. A
    store opens no connection until it's opened or first used, so a command that needs no daemon
    starts none. Opening it opens three side by side, two for operations and one for NAR reads, so
    neither a build's hold, which keeps an operations connection for itself, nor its first add or
    re-add pays a handshake, which on Lix is a daemon process of its own on every platform
    (`daemonLoopForSocket` in Lix 2.95.4 `lix/nix/daemon.cc` re-executes itself for each). A
    connection is reused only after an operation finished cleanly. An error, or a dropped future,
    closes it, and the daemon interrupts whatever it was doing for that connection, a running
    build included. A daemon error comes back in the daemon's words with its last log lines.
- **CLI.** `CliStore` always works and serves as the conformance oracle. `.drv` files go through
  `nix derivation add` in the JSON dialect of the implementation on the PATH, each starting as soon as
  its own inputs are added, and each implementation checks the output paths it's given against its
  own. Sources go through a throwaway local binary cache whose `.narinfo` carries the references and
  the content address, and `nix copy --from`; no other CLI command adds a path with references.
  Builds, validity and path info use `nix-store` with many paths per invocation, NARs come from
  `nix-store --dump`, and roots from `nix-store --realise --add-root`.

Lix plans to replace the legacy protocol with Cap'n Proto RPC once that's stable. When it does, that
becomes a third implementation of the same trait. The core owns global concurrency: a pool of
long-lived connections and one build-slot semaphore. It doesn't rely on the daemon's `max-jobs`, which
is counted per connection.

**Trust.** Shikumi works as an untrusted daemon user. Adding `.drv` files, building them, adding
content-addressed paths with references, reading NARs, registering indirect roots and collecting
garbage all work untrusted, and the conformance checks prove each with an untrusted test user on every
implementation, through both transports and over `ssh-ng`, where the far side's user is untrusted
too. A path whose content address doesn't reproduce it is refused on every implementation: the daemon
checks it for an add through the worker protocol, and `nix copy` refuses one without references before
it reaches the daemon. Shikumi never sends a derivation whole for the daemon to build, which every
implementation refuses for an input-addressed one from an untrusted client; it adds the `.drv` and
builds that. [The capability page](../reference/capabilities.md#store-conformance) lists each
implementation's answers. Two things need the machine's admin, and the core detects and reports each
instead of failing silently:

- **Substitution** from a Shikumi cache needs the cache in `trusted-substituters` and its key in
  `trusted-public-keys`.
- **Remote builders** need input-addressed inputs that don't verify themselves (toolchain context
  outputs, Shikumi's builders, locally built tools) to be signed. Shikumi signs them with a key the
  remote's admin adds to `trusted-public-keys`. Content-addressed and fixed-output paths need no
  signature.

### Caches and roots

- **Action index.** A Shikumi-level index of which unit outputs are known to exist locally and in each
  binary cache, so the core asks a cache only for paths it expects to find. A cache can publish one
  manifest per commit, so a fresh worktree fetches one manifest and then targeted NARs. **Current:**
  the local index, a row per action's derivation naming the content-addressed output it gave,
  whichever executor ran it, in the state database. It's a hint: what decides is a hold. A row whose
  output the store has lost goes at the warm manifest's next refresh. The cache side is a
  target.
- **GC roots.** Each build writes one manifest whose references are every live unit output and
  `.drv`, unless the worktree's newest generation already names that set. The worktree roots it at
  `.shikumi/roots/`, beside a bounded number of previous generations.
  A deleted worktree leaves a dangling root, which the next GC drops along with whatever only it held.
  **Current**, in `shikumi-outputs`:
  - A manifest is a content-addressed path listing the paths it names and referring to them. A set
    larger than 4096 paths is a tree of manifests split by the paths' hash characters. A path's place
    depends only on its own hash, so a build that changes a few outputs re-adds the few manifests above
    them and finds the rest valid.
  - `Generations` keeps a directory's newest generations, numbered, each a plain link to its
    manifest. The directory registers one indirect root, `root`, on a manifest naming the kept
    generations' manifests. The daemon's collector walks each root's closure on its own, so one root
    per generation would walk every output they share once per generation; one root walks the union
    once.
  - Writers take the directory's lock file. Every link appears by a rename, and the new `root`
    replaces the old one before an older generation's link goes, so the directory always roots a
    whole set of generations.
  - A build whose set is the newest generation's adds no generation, so a no-op roots nothing
    new; anything else, a root a writer that died left behind included, gets a new generation.
  - A build's set is its outputs and its units' snapshots: the ones it published, and those the
    newest generation roots for a unit of its plan that published none. `Rooted` in
    `shikumi-outputs` is that one rule. Each generation lists its snapshots in a file beside its
    link, written before the link, so the next build, a no-op among them, finds them without
    the store; a generation without one roots none, and the next build lists them again.
  - A worktree moved or copied keeps its links, but the daemon's registration of its root names
    where the link was made, so the next collection would drop it and take what it roots. A build
    whose set is unchanged registers the root again when the registration doesn't point back.
  - **The no-op guards.** A build that roots its outputs decides from files whether it needs the
    daemon at all: the store is the local daemon's, at the store directory its files are in; the
    plan came from its cache; the generations' links and the root name manifests on disk, and the
    root names exactly the kept generations; every unit was found, and their outputs with the
    snapshots `Rooted` keeps are the newest generation's set; the daemon's registration of the
    root points back at its link; and every path of that set is on disk. `Guard` in
    `shikumi-outputs` is their one definition. They read links, the generation's snapshot list and
    stat paths, never the store's database. They're worth their checks because a connection costs
    the daemon's start, and Lix starts a whole process for each connection on every platform,
    where CppNix and Determinate fork without exec. A validity query reads only the database's
    registrations, never the files, so a path removed outside Nix's rules passes it and fails the
    stat; the one case the query catches and the guards miss is a registration lost with its files
    still there.
    The guards take the registrations to be under `/nix/var/nix/gcroots/auto`, as CppNix 2.35.3
    and Lix 2.95.4 and 2.96.0 make them (`addIndirectRoot` in `gc.cc`). How they behave on
    installs outside NixOS, Determinate's daemon among them, isn't verified; a daemon that keeps
    its registrations elsewhere fails the registration guard, which costs the build a query.
  - The link is on the daemon's machine, so a root goes through the local daemon only, and the
    `ssh-ng` transport refuses it.
  - Every check whose answer decides what's reused, named or rooted is a hold, not a bare validity
    query: the transport takes the daemon's temporary roots on the paths, on a connection kept for
    the hold, and then asks which are valid. A path found valid stays valid until the caller drops
    the hold, whoever collects meanwhile. A hold grows: a build puts every check it makes into one,
    rooting its outputs included, on one connection, which the hold takes from the pool's idle ones
    or opens on its first check, so it pays at most one handshake however many it makes. Checks
    made at once go to the daemon together, as one request, so a thousand units finding index hits
    at once wait for a few round trips, not a thousand in turn. Building a manifest tree, writing a
    generation, refreshing the warm manifest, re-addressing and pushing each hold what they found
    until they've added, rooted or uploaded it. A path about to be produced is held before it
    exists: one derivation per unit holds a unit's `.drv` and its output before adding the one and
    building the other, so each stays held whichever connection or process adds, builds or reads it.
    The CLI transport keeps no connection between commands, so a hold keeps a process instead,
    `nix-store --serve --write`, whose serve protocol takes a temporary root on every path it's asked
    about, valid or not yet, and keeps it until the process exits. It exits with its holder, killed or
    not, once its input closes.
- **Eviction.** Nix GC has no notion of least recently used, so Shikumi keeps a warm manifest of
  recently hit outputs with its own last-used times, shared by every worktree, and leaves the rest to
  the daemon's GC. **Current:** `WarmManifest` in `shikumi-outputs`. A hit writes the last-used time
  to the state database. A refresh drops what expired and what the store doesn't hold, and roots
  the rest as one generation in the user's state directory, so what expired is collectable as soon as
  it's written. The same refresh retires the action index: it asks the store about the warm outputs
  and every action row's output in one batched check under one hold, and drops the warm rows and
  action rows whose output is gone in one transaction. Action outputs it finds valid stay in the
  index but aren't rooted, since only a hit makes an output warm. The scheduler that hits and
  refreshes it isn't built.
- **Non-redistributable marks** travel with an output, and the push path refuses to upload a marked
  path to a public cache. They're current, in the same record as provenance.
- **One owner for shared state.** Commands run concurrently: two builds in two worktrees, or a build
  beside a format. The action index, provenance records, the warm manifest with its last-used times,
  the memo table and the format cache live in one per-user state database that every command writes
  through transactions, so the database is their single owner. Each worktree's root generations are
  written by atomic rename under a per-worktree lock. The database's schema is versioned, with
  migrations, as [Contracts](#contracts) explains. **Current:** `shikumi-state` owns the file,
  `state.sqlite` under `$XDG_STATE_HOME/shikumi`, and is the only code that opens it. It holds
  provenance records, the local action index and source-reads index, the warm manifest's times and
  the store snapshots of incremental sessions.
  - It's SQLite in WAL mode, so reads run beside a write. Every write transaction starts with
    `BEGIN IMMEDIATE`, taking the write lock before it reads, so two commands can't both read a
    value and lose one's update. A transaction that finds another command holding the lock waits
    for it.
  - Commits are synchronous to the disk, since a lost provenance record would leave an asserted output
    unrecorded.
  - A process's writes have one owner, its committer: a thread with its own connection that takes
    every write queued for it into one transaction, each under a savepoint, and answers each caller
    once that transaction has committed. A write that fails rolls back alone. A wide build's units
    finish by the thousand, so their records share a few commits rather than each paying an fsync
    in turn behind the lock, and the lock is only ever contended between processes. The queue is
    bounded, and the committer ends with the database, after answering what's queued.
  - Reads run on Tokio's blocking pool, never on the runtime's workers, and no more at once than
    the connections the database keeps open for them, so a wide build's thousand lookups queue for
    a connection rather than each opening one.
  - A migration runs under the write lock, and a database from a newer Shikumi is refused.

### Environment features

Each has one owner in the core, and each reads the registry document rather than its own copy:

- **Task engine.** Verbs, steps, `after` and `afterVerbs`, resource classes, checkout locks,
  requirement tags, the lease hook, soft edges for advisory pre-run services, and cached steps as
  derivations. Ordering and selection are different relations in its graph.
- **Service manager.** Per worktree, independent of the shell. See [the next section](#service-supervisor).
- **Hook installer.** Writes, retires and reports its own shims under the worktree's hooks path, and
  dispatches staged files to exactly one format and one lint scope each.
- **Format multiplexer.** One formatter per file, scoped per project, with a content-keyed cache shared
  across worktrees. Whether it wraps treefmt or is Shikumi's own is **open**.
- **Shell activation.** Builds the environment from the cached context, replaces PATH, and emits the
  activation for bash, zsh or fish.
- **Query and trace.** The affected query, dependencies, reverse dependencies and "why did this
  rebuild", plus build traces with time by phase.

### Service supervisor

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

## Contracts

| Contract | Format | Owner | Readers |
| --- | --- | --- | --- |
| Registry document `shikumi.registry` | JSON with a schema, `registry.schema.json` version 1.0 | `shikumi-registry`'s checker produces it from the serialized declarations | every step and service, repository tools, the viewer |
| Serialized declarations `shikumi.declarations` | JSON with a schema, `declarations.schema.json` version 1.0 | declaration layer | the checker |
| Lock `shikumi.lock` | JSON lines, one artifact per line, sorted and sharded, with `lock.schema.json` for `lock.json` and `lock-entry.schema.json` for a line, version 1.0 | `shikumi-lock` | the producer, reviewers, grep |
| Toolchain context `shikumi.toolchain-context` | JSON with a schema, `toolchain-context.schema.json` version 1.0, unpublished | `shikumi-registry`'s producer, from the catalog | backends and shells, once they exist |
| Build trace | JSON lines with a schema, `trace.schema.json` version 3.1 | core | benchmarks, profiling tools |
| Cache manifest | JSON with a schema | core | core on other machines |
| Benchmark record | JSON lines with a schema, `record.schema.json` version 7.0 | benchmark harness | benchmark comparisons, the execution measurement, every backend's speed claims |
| Overhead fixture graph | JSON with a schema, `overhead-units.schema.json` version 4.0, which writes its version as `{"major", "minor"}` like every other contract | benchmark harness | the execution measurement |

A contract changes only through a reviewed design change, by a version bump its schema records. Seven
contracts are current: the two benchmark contracts, with their schemas in `bench/schema/`; the build
trace, owned by `shikumi-trace` with its schema in `crates/trace/schema/`; the registry document, the
serialized declarations and the toolchain context, with their schemas in `crates/registry/schema/`;
and the lock, with its schemas in `crates/lock/schema/`. A trace is a header line, then a line per run
of a step, timed on the monotonic clock from the trace's start, and a line per unit saying which
executor ran it, and whether as one process with its pair, or that it was reused. A build ends it
with a line saying the source and output bytes it sent and, when it keeps incremental sessions, how
many work products those took from the sessions they were seeded with, since a session is kept
after its unit's line. Its steps are the same closed set a benchmark record's buckets name, so a
measurement and a trace of the same build agree.

The state database isn't a contract: no other program reads it. It's the core's internal state, with
a versioned schema and migrations so a newer Shikumi opens an older database.

### The benchmark harness

The benchmark harness is a maintained component, the `shikumi-bench` crate in `bench/`, and it's
current. It owns the fixture generators, the native-tool baselines and the two benchmark contracts
above. Every speed claim in Shikumi is measured through it. [The capability page](../reference/capabilities.md#benchmark-fixtures)
says what it provides today.

## Scale

Shikumi is designed for repositories of 100k source files, a few thousand crates and many teams.

- **Edit loop:** O(affected units) `.drv` writes and builds, plus one batched validity query. The
  evaluator isn't in it. Each unit the edit reaches costs an index lookup and, when its output can
  be reused, one more round trip on the build's hold.
- **No-op build:** a stat per input of the plan cache's key and a read and parse of its entry,
  which grows with the units; a stat of each file of every path package's source; one read of the
  action index per wave of the walk; then the no-op guards, a stat per output and kept snapshot,
  a few links and the newest generation's snapshot list, with no connection to the daemon, or,
  when one fails, one batched validity query over the sources, what the walk found and the
  generations' manifests and snapshots.
  Synthesizing every unit's derivation for the lookup is linear in the plan, spread across the
  data-parallel pool a wave at a time. Target 300 ms or less.
- **Shell entry on a cache hit:** a stat per keyed Nix file, rehashing only changed ones, and a read of
  the kept document. Target 0.2 s or less. Producing the registry document on a hit measures 89 ms
  at 3000 projects and 6002 tracked `.nix` files and 281 ms at 10000 projects and 20002 files, on 16
  cores: it grows with the document, which a shell needs only part of.
- **Closures:** a build keeps each path's references once, so its table is linear in the paths
  and references its units read. A unit's closure is a walk of those, linear in the closure. The
  engine compares it in order with the closure its build slot's last run had, a comparison per
  path, and hands the slot only the difference, which the slot works out and mounts and unmounts
  alone, so the slot's work and the kernel's serialized mount work follow what changed between a
  slot's runs rather than a unit's reach. Clearing the slot's view reads each name in it, a lookup
  by name each. After a run its process looks up each bind the run made,
  and the ones it kept only when it heard a change. It holds an inotify watch for each directory
  above a bind a program could reach, so a slot's watches grow with the directories its reach
  spans, against the user's `fs.inotify.max_user_watches`, and each slot holds one instance
  against `fs.inotify.max_user_instances`.
- **Store:** one path per unit stage, so millions of small paths over time. GC and SQLite
  registration at that scale are measured before anything depends on them.
- **Roots:** a generation re-adds the manifests above the outputs that changed, about one per 4096
  live paths changed plus the tree's top, and one small manifest over the kept generations. A build
  whose set is unchanged adds none and asks nothing beyond the build's one query. Finding
  which changed hashes every manifest of the tree once, linear in the live set, across the
  data-parallel pool and keeping only their addresses in memory. A hold is a temporary root per
  path, so it's linear in what it holds. A worktree registers one root, so a collection walks its
  kept generations' union once.
- **State database:** a provenance row per output, an action row per unit's derivation, a
  source-reads row per run of a unit with a source-reads key, a warm row per recently hit output
  and a snapshot row per session key, each looked up or written by its indexed path, so a batch
  costs what it touches. Source-reads rows are a few at most per key, but keys aren't bounded: a key
  names every input but the source, so each change upstream gives every dependent a new one. Time
  bounds them instead: a row stays only while a run records it or a build reuses it within the
  expiry, or until a build finds its output gone, so the index holds the units of the commits built
  or reused in that window, a few sets each. A unit's build records itself in one write, and
  writes queued together share one commit, so the fsyncs a build pays grow with how far its units'
  finishes are spread, not with their count. Expiring the warm set costs what it removes. Refreshing
  its manifest reads the whole warm set and the whole action index, holds their outputs in one
  batched check and deletes what's gone by primary key, so it's linear in warm rows plus action rows
  and runs in an eviction pass rather than on every build.
- **Lock:** linear in the number of artifacts, sharded so concurrent changes rarely conflict.

## Invariants

[The philosophy](../philosophy.md) holds the laws every part keeps, such as using only what all three
Nix implementations share and having one owner per concern. These are the invariants this design's
own mechanisms hold, with the part that holds each and the check that proves it. The checks are
accepted targets like the rest of the page, except those marked current.

| Invariant | Held by | Checked by |
| --- | --- | --- |
| A computed `.drv` path matches each implementation's, bit for bit | [derivation synthesis](#derivation-synthesis) | the `conformance-*` gate checks against CppNix, Determinate Nix and Lix; current |
| Cached outputs are reproducible | [each backend](#early-cutoff) | its determinism check: two sandboxed builds, compared |
| A re-addressed output has no reference to its own store path | [early cutoff](#early-cutoff) | `readdress` refusing it, checked on every implementation; current. Before that, the determinism check's scan for the output's own path |
| A cached output was produced with only its declared inputs visible | the Nix sandbox, or [Shikumi's own](#execution) | the owned sandbox's escape tests in the gate, current; the sandboxed build re-checking [discovered inputs](#language-backends), a target |
| An asserted output is never shared until a sandboxed build confirms it | [provenance](#provenance) | the push path's refusal, checked against every implementation; current |
| Daemon operations work as an untrusted user | [store transport](#store-transport) | a run as an untrusted test user on every implementation, through each transport; current for adding `.drv` files and sources, building, reading NARs, indirect roots and collecting garbage |
| A worktree never has two supervisors or a lost service | [service supervisor](#service-supervisor) | the four lifetime tests |
| Every Nix implementation serializes the same declarations and yields the same findings, for declarations that don't inspect the evaluator | [declaration layer](#the-declaration-layer) | the `registry-no-builds-*` gate checks, which hold each implementation's serialized declarations for every fixture, and its classified evaluation failures, to one tracked reference, and the registry crate's tests, which hold the document and the rendered findings those declarations give; current |
| A project's declaration comes out the same evaluated beside others as evaluated alone | [declaration layer](#the-declaration-layer) | the `registry-no-builds-*` gate checks, which compare every project of a failing fixture on one core with the same project focused on, and the producer's tests over every mix of failures; current |
| No builds during evaluation, no import-from-derivation | [declaration layer](#the-declaration-layer), evaluating through [the context cache](#context-cache) | the `registry-no-builds-*` gate checks, one per implementation, which plant output reads in a declaration and in the catalog, a `builtins.exec`, and the toolchain context's `outPath`, that the producer has to refuse, or for the context compute without building, with a control that reaches each; current |
| An evaluation reads only the keyed files and the locked nixpkgs | [the context cache](#context-cache) | the `registry-no-builds-*` gate checks, which plant a store path with its context stripped, an untracked file, `.git`, a file outside the repository, a symlinked directory, an absolute symlink, a file that isn't `.nix`, the clock, the host's system and a search-path lookup, each refused with a control that reaches it; current, with the limits under the context cache |
| The registry document holds no store paths and is identical across worktrees of one commit | [declaration layer](#the-declaration-layer) | the checker refusing a store reference or the repository's location, and taking the hash out of every store path a finding quotes, and the `registry-worktrees` gate check, which compares two worktrees with different untracked files and plants the location's name and a listing of the repository, which have to give the two the same findings while a control evaluating each checkout itself tells them apart; current, with the limits under the context cache |
| A cache hit is what a miss would give | [the context cache](#context-cache) | the registry crate's tests, which change each part of the key alone and have to miss; current |

The owned sandbox's escape tests read undeclared files and store paths from inside it, and attack
its mounts, descriptors, network and process tree.
