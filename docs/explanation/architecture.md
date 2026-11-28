# Shikumi architecture

This page says how Shikumi is put together: who owns what, how a build and a shell entry flow, and
which invariants hold. [The capability page](../reference/capabilities.md) says what Shikumi provides.

Everything here is an accepted target unless it says it's current, and the sections marked **open**
are mechanisms still being chosen, each with what decides it. Five parts are current: the
repository's foundation (the gate, its checks in `tools/repo-check/`, the reader of Nix's
internal-json log in `tools/nixlog/` that the gate shares with the harness, and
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
the data-parallel pool or the blocking pool and never on the runtime's workers. `shikumi-parallel`,
in `crates/parallel/`, owns both pools: every job either runs is started through it, which records
the call that started the job for the trace's wake lines. It also builds a build's runtime, whose
blocking pool starts one thread per core the process may use before the build begins, counted at
run time with affinity and cgroup limits, and keeps every thread it starts for the runtime's life,
so a job started during the build finds a thread waiting and the runtime's thread never stops to
start one. That count is where the pool starts, not a cap: past it, a job starts a thread as it
would in any Tokio runtime, and that thread stays too. Every task belongs to the command that
started it and is cancelled with it; Ctrl-C stops outstanding builds through the transport before
the process exits.

**Current:** the engine, `shikumi-engine` in `crates/engine/`, owns a build's concurrency and
cancellation. One set of build slots bounds how many units' processes run at once, whichever executor runs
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
  A cache is never synced, and an unclean end of the system can leave a file with the stat it had
  and other bytes, so a cache vouches only in the boot that wrote it: Linux's boot id, or the time
  macOS booted, is recorded with it, and a cache from another boot is read as empty.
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
  whose process is gone. A stat cache's temporaries go once no writer holds their lock, which the
  kernel drops when the writer ends, so a writer in another pid namespace keeps its own. A store no run has used for 30 days goes with its pins, its state and its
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
leaves every unit's identity as it was. Its libc is fetched from libc's own entry in `Cargo.lock`,
so an edit to any other line of the lock leaves it too; the gate's `rust-builder-lock` check holds
that.

- **Command.** `shikumi build` is `shikumi_rust::cli`: it limits the data-parallel pool before
  anything uses it, runs the process's one current-thread runtime, and plans, scans the sources
  and makes the plan from them while it opens the state database, since none of these needs the
  store or the others. Any build may ask the store, so it starts opening its connections to the
  local daemon at its start, beside them, in a task the build owns, timed as its connect step.
  Whichever step asks the store first, the engine's walk on finding a unit the action index
  doesn't know or a [no-op guard](#caches-and-roots) that fails, waits only for what's left of
  that open. A build that never asks, as one that changed nothing doesn't, drops the open as it
  ends, without waiting for it, and keeps none of its connections. The engine then adds the sources the
  store lacks that it has to hold, builds, and roots what it built in the
  workspace's next generation before the build's hold goes, unless the newest generation already
  roots exactly that; a build whose last adds hadn't landed when its units were done names its
  set and hands the rest to the worktree's ingest owner, which roots it, as
  [Execution](#execution) says. Its trace runs from the command's start, so connecting, planning (the plan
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
  checksum, unpacked by a unit that runs GNU tar under the builder's `wait`, which holds the
  builder's output open until tar has exited. Any other package is read from disk and
  added by content, laid out from the workspace's root, so a test's `CARGO_MANIFEST_DIR/../..`
  lands where it does in the checkout, and a checkout's location never reaches a unit. Its source
  holds what its units may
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
  stat per file. Every file streams from disk through a buffer, into its digest and the NAR's hash.
- **Source trees.** A build that may run in the owned sandbox keeps each source read from disk as a
  tree under `.shikumi/sources/trees/`, in a directory of its package's own: a directory named for
  its store path and laid out as its NAR, whose files are hard links into `.shikumi/sources/files/`,
  one per digest, beside a list of the files it links. A tree is made in its NAR's order, depth
  first and each directory's entries by name, as Nix unpacks a store path, so where the workspace
  lists a directory in the order its entries were made, as btrfs does, a tree lists as its store
  path does. A file goes there once, copied from the
  checkout and held to the digest its source was keyed by as it's copied, so one that changed since,
  or that's turned into anything but a file, is refused. A file takes its digest's name only once
  it's whole, and a tree its store path's once it's made, so a build that dies, or a tree that fails
  part way, leaves only temporaries. Nothing is synced: the trees are rebuilt from the checkout, so
  they're made crash-safe by the boot they were made in, which the trees' directory records, and
  the first build of another boot, the one time a file renamed into place can come back short,
  discards every tree and stored file under the trees' lock alone and makes them again. A temporary
  takes a name nothing else holds, since another process can hold the one this process would take.
  A tree is never written again, and its files are read-only; its directories
  stay writable by their owner, as a checkout's are, so `rm -r` or `git worktree remove` removes the
  trees with their worktree. An edit's tree costs a link per file and the bytes of the files it
  changed. The owned sandbox shows a unit the tree in its source's place, apart from a source a
  program of its package's own may list. A build script's run, and a compile that loads a proc
  macro, run the package's code over its source, so a source either reads keeps no tree and every
  unit of the package is shown its store path, since the source is in the store for those units
  anyway, and a store path lists as a derivation's does on every filesystem: a tree and
  its store path are two directories, and how each lists turns on its filesystem as well as the
  order its entries were made in. rustc itself lists no source directory, since it opens only the
  files a module tree and an `include!` name, so every other source keeps its tree and an edit to
  it sends the store nothing. The owned sandbox still adds each
  source its hold found missing at the build's start, in one request before any unit runs: an
  output can name it, as a test that reads its package at run time does, and a program run right
  after the build reads it in the store. What that sends follows the edit, not what the build
  makes. No other executor reads a tree, so a build that asks for derivations, or runs where the
  owned sandbox doesn't exist, keeps none and adds every source the store lacks before its units
  run; one that asks for the owned sandbox and falls back has made its trees for nothing.
  Confirming an output reads its sources from the store, so the engine refuses a confirmation whose
  sources the store has lost since, naming them; the push path's derivation builds add them. Each of a plan's
  inputs holds the trees' lock shared for as long as it lives. A build that can take the lock alone
  removes, once its own trees are made, every other tree of the packages it built, the trees of
  every package outside the workspace's metadata, and the files only those trees linked, read from
  their lists, so a build of one selection keeps another's trees and a build that removed nothing
  lists no file. Where a list can't say what its tree linked, because temporaries were left, or a
  list is missing or names anything but a stored file, that build removes every stored file no tree
  links. rust-project.json gives a package read from disk its directory on disk, since its source
  needn't be in the store.
- **Units.** A library is a metadata unit and a codegen unit running the same rustc command, which
  the builder stops at the `.rmeta` for the metadata unit, so both give one crate hash. A library
  compiles against the metadata of every library it reaches; whatever links reads rlibs. Its unit
  names only its direct libraries, and finds the rest through their
  [reach nodes](#rust-reach-nodes). A proc macro, a build script's compile and its run, and each
  workspace member's binaries, examples, tests and benches are units of their own, a test or bench
  as its harness. The owned sandbox runs a library's two units as [one process](#execution).
- <a id="rust-unit-cost"></a>**Cost.** A compile weighs its package's source files, counted once
  per package from its source's listing, so a crate several times its neighbours' size heads its
  chain for a [build slot](#execution) rather than waiting as long as a leaf: its compile time grows
  with its source. A registry crate's files aren't known until its unpack runs, so its compiles
  weigh one, as its unpack, a build script's run and a node do.
- **Flags.** `-C metadata` is a hash of the package's name, version, origin, features, compiler and
  its dependencies' hashes. A library's is the first hash, of that and then of it with a count,
  that puts its [crate id](#rust-crate-ids) below every path package's for a registry or git
  package, and above every other's for a path package. On Linux rustc reads a package's source
  through a link the builder makes at `/build/source`, the same path under either executor and after every edit, since rustc hashes
  a source's path into its incremental session through the remapping. A unit's `CARGO_MANIFEST_DIR`
  is the package's directory in its source's store path, which is the same in every checkout of the
  same files and holds what a test reads of its package at run time, as the checkout does under
  Cargo. An edit moves it, so a session that read it through `env!` is checked against the next
  compile's environment with each source's store path compared by its name: rustc expands `env!`
  afresh in every session, so the new value reaches the compile. The link's path is remapped to the
  source's place relative to the workspace's root, with `--remap-path-scope=all`. Every link on
  Linux uses lld, on every core: its output is the same bytes whatever its thread count, which a
  test links on one thread and on every core to hold. wild's output on several threads differs
  from run to run, and wild on one thread links far slower than lld on every core. lld runs
  through nixpkgs' bintools wrapper, which sets the dynamic linker and, by default, builds each
  link's rpath by starting a `realpath` for every `-L` directory. A link that no build script names
  a library, search directory or link argument for, its own or a library's it reaches, can only
  take the toolchain's own rpath. The toolchain carries that rpath in its `link-rpath` file, read
  when the flake builds it from a probe link of a binary and a proc-macro, which must agree. The
  builder gives such a link that rpath itself and turns the wrapper's search off, so the link starts
  no `realpath` and comes out the same bytes. A link a build script names something for keeps the
  wrapper's search.
- **Named libraries.** A compile gives rustc each library it reads, in `--extern` for its direct
  ones and `-L dependency=` for all of them, at a path named for the library's unit,
  `.shikumi-<unit>` in the store directory, never at the library's store path. rustc 1.99.0 hashes every dependency's path into
  each codegen unit of a crate that links, through `used_crate_source`, and canonicalizes a crate's
  location first, so a library rebuilt at a new store path, or a link to it, would have every
  binary and test harness downstream compile every codegen unit again. The owned sandbox binds the
  library there read-only, an entry of the store view like its inputs, which
  [Execution](#execution) describes. A daemon's sandbox can't bind, so under a derivation the
  builder links each library its action and its nodes name there, in the store directory the
  daemon makes for each build and lets the builder's group write; those runs start empty, so where rustc read a library from
  decides nothing. rustc writes its output into one fixed name there, `.rustc-out`, a link the
  builder makes to a directory inside the output, and the builder renames the files into the
  output, on its own mount: rustc hashes `--out-dir` as given into its dependency graph, so a
  session made under one gives none of its codegen to a compile under another, and a link keeps
  the name the same while the output's path changes.
- <a id="rust-reach-nodes"></a>**Reach nodes.** A library with libraries below it has two nodes,
  small files the engine writes rather than runs: one for what reads its metadata and one for what
  links it. Each names what a compile reading the library needs beside it, which is the library's
  own direct libraries, as metadata or rlibs, a proc macro's library either way, and for a link
  their build script runs, and their nodes in turn. A unit's action lists its direct libraries,
  their nodes and, when it links, their runs, so making it costs what its direct dependencies
  cost. The builder reads the nodes when it runs and gives rustc every library they reach, in the
  order of their units' names. A node's store path refers to everything it names, so it stands
  for every library under it: a change two levels down changes the nodes above it, and with them
  every action that reads them, as it changes every crate Cargo rebuilds. The engine checks that a
  node's file names, by store path, exactly what the node refers to, so nothing it names is
  outside its closure, and refuses a node naming a node the build doesn't have, or naming an input
  by anything but a store name. A name given two libraries by what one compile reads, its own
  libraries included, is refused by the engine and the builder alike, rather than shown as
  either; a node's file refuses to hold a word it couldn't read back as itself. A publish to the
  store sends a node after the nodes it names, as it sends every path after those it refers to.
  Under a derivation the engine holds a node before adding it, as it holds every path it
  publishes. A derivation's build is given the node's whole closure, which CppNix 2.35.3
  and Lix 2.95.4 and 2.96.0 compute from its input sources and bind into the sandbox
  (`derivation-building-goal.cc`, `derivation-goal.cc`), as Determinate Nix 3.24.2 does through
  the same files. A node depends only on what's below its
  library, so it's ready before the library's own compile is, and never waits for it.
- <a id="rust-crate-ids"></a>**Crate ids.** rustc picks which upstream crate supplies a generic
  instance several of them export by the id it derives from each one's name and `-C metadata`:
  the lowest supplies (rustc 1.99.0 `upstream_monomorphizations_provider`,
  `rustc_codegen_ssa/src/back/symbol_export.rs`), and its id is in the instance's symbol. An edit
  that made a crate stop exporting such an instance, or start, could move the supplier, and every
  dependent's codegen units that use it would compile again, byte for byte as they were. Shikumi
  computes the id as rustc does (`StableCrateId::new`, `rustc_span/src/def_id.rs`): SipHash-1-3
  with zero keys over the crate's name, its `-C metadata` values, whether it's an executable and
  the version string `rustc -vV` prints first, asked with `RUSTC_OVERRIDE_VERSION_STRING` unset,
  since that changes what rustc prints and never what it hashes. It picks each library's
  `-C metadata` so a registry or git package's id is in the lower half of the range and a path
  package's in the upper, so a registry or git crate that exports an instance supplies it whatever
  path packages do. Among path packages the lowest still supplies, so where no registry crate
  exports an instance an edit can still move it between them. A crate built at opt-level 2 or 3
  shares no generics, and one at 0, 1, `s` or `z` does (rustc 1.99.0 `share_generics`,
  `rustc_session/src/config.rs`). The id is rustc's internal one, verified only for the toolchain
  the flake pins: a test reads every id that rustc gave the crates it compiles from their symbols
  and fails when one isn't the id computed here, and then checks rustc took the instance from the
  crate the ids put lowest. Nothing checks the formula at run time, so a toolchain set through
  `SHIKUMI_RUST_TOOLCHAIN` whose formula differs builds correctly and loses only the saving.
- **Lints.** A workspace member's units take the lint flags Cargo 1.99.0 gives them for its
  `[lints]` table, its own or the `[workspace.lints]` it inherits, read from the manifests Cargo
  read, each parsed once and side by side however many members inherit the root's table, since
  neither Cargo's metadata nor its unit graph carries them, and kept in the plan cache
  with what Cargo printed. They come after the codegen options and before the cfgs, where Cargo
  puts them. A package outside the workspace keeps `--cap-lints allow`.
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
Linux first. Each crate builds with Cargo's codegen-unit count and links with lld. There's no
codegen driver.

- **Warm state is trusted input.** A unit starts from a session of an earlier compile, which changes
  how fast it builds. rustc doesn't verify its incremental cache, so a wrong session can change what
  it produces. Only Shikumi produces sessions, and a snapshot is shareable only when a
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
- **Lifecycle.** A build never writes into a snapshot. A worktree keeps its own latest session per
  key, in a slot of the key's own in its sessions directory beside its root generations, which is
  in [the memory root](#the-memory-root) when the worktree is, with a lock per key, and
  seeds from that first: a run takes the key's lock and works in the slot until its session is
  kept there or given back, so no copy sits on the waiting path and no session moves through a
  directory other keys share. A run whose key another run holds, a copy's, and a build without a
  worktree work in a directory of their own, seeded from a copy where there's a session to copy,
  and keep nothing. A snapshot is the fallback when the worktree has none: a first build, or a
  build whose own session didn't check out. A build that didn't start from its worktree's own
  session publishes the one it leaves as a snapshot in [Shikumi's cache](#shikumis-cache): a NAR
  in a file, written under a temporary name, synced and renamed into place, and then recorded in
  [the state database](#caches-and-roots), off the units' waiting path, by the worktree's ingest
  owner or the build where none runs. Two concurrent builds of one crate each publish a complete
  snapshot or nothing; whichever records last is the one other worktrees fall back to. A worktree's
  generations keep, beside its outputs, the snapshot each unit published last, until the unit
  publishes another or leaves the plan, so a build seeded from its own sessions, which publishes
  none, keeps the ones it has. A snapshot no generation keeps goes with the cache's eviction.
- **Where a run works.** Under the owned sandbox, a run's slot is bound writable at
  `/build/incremental` in its sandbox, and the builder points rustc's incremental directory there,
  so the session stays in its slot whatever filesystem the run's output is on. rustc's work
  directory is inside the session, on the session's mount, since rustc hard-links each work product
  between its work and the session, and the builder moves what rustc made into the output by a
  rename, or by a copy where the output is on another mount. rustc's incremental directory is
  untracked and a session is found by crate name inside it, so the bind costs no reuse. A run that
  stops at its metadata works in its own `/build` and copies its one file. The bind is the slot's
  own for the run, inside its scratch, so it goes with the run however the run ends, and nothing
  has to bring a session home after a killed engine. A derivation's build has no slot, and keeps
  its session at the fixed path its action names, which goes with the build.
- **What a run replaces.** Shikumi removes no session rustc replaced: rustc 1.99.0 collects its
  own, inside its process, when it loads a session and again once it has finished its own, and
  deletes every finished session but its own and the most recent other (`load.rs` 197-205 and
  `fs.rs` 296-350 and 590-866, `all_except_most_recent`, in `rustc_incremental/src/persist/`).
  That happens after the engine checked the session it bound and before the keep records what
  rustc left, so a removed session's links into the kept one, whose ctime the removal moves, never
  read as a change since the keep. The kept session is whatever rustc left, two sessions of a
  crate at most, as under Cargo.
- **What a keep leaves to remove.** A keep records the session where it is and removes nothing.
  A slot given back that rustc had finished a session in, a session a seed was refused for, and a
  slot that's unusable or past its bound are renamed whole into the worktree's sessions
  directory's set-aside, which shares no inode with a kept session. The
  worktree's ingest owner removes it once it has let the ingest lock go, with the run directories
  builds set aside in the engine's work directory, as [Execution](#execution) says, so no build
  waits for either and a wait for the owner waits for all of it; a build that hands the owner
  nothing starts it only to remove, in a process group of its own, handing it the owners' running
  lock it took, and goes on. A remover holds the set-aside's lock, so the next one waits and finds
  whatever came meanwhile, and takes the directory once it's empty, so a build tells there's
  something to remove from one stat. A crash between a rename and the removal leaves only whole
  trees nobody reads, which the next remover takes. Where no owner can start, the build removes
  them itself.
- **However a run ends.** rustc 1.99.0 never changes the session it was given while it compiles:
  it hard-links the last finished session's files into a working session of its own and lets the
  old one go only once the new one is finished, and the next compile passes over a working session
  it finds. So a run that fails, a run a sibling's failure or a dropped build stopped, and a run
  whose process was killed all give the session they took back to the worktree as they left it,
  with the reads file the builder removed as the run started put back from a link the run kept,
  and its stats recorded as it goes back, at once, when the build ends, or at the next build. One
  in which rustc finished a session of its own isn't the seed any more, and goes instead. Each run
  owns its slot through its key's lock, held until the session is kept or given back, which the
  kernel releases when its process ends; a killed run's slot is given back by the next run that
  takes the key's lock, whatever pid namespace either process was in, and a slot another run holds
  is passed over, by a seed and by the bound alike. A build joins its warm work before it returns, failed or not. Warm state is a cache:
  anything that goes wrong with it, a slot that doesn't check out included, is a warning, and the
  unit runs unseeded.
- **Bounds.** A worktree's sessions go with its root directory, and only the latest per key is
  kept, which holds what rustc left: a crate's newest session and the one before it, two sessions
  of disk a crate, whose files share the work products the newer reused. After each build that ran a unit, a slot nothing took, copied or kept in seven days goes, unless a run holds it,
  and past 8192 slots the ones used longest ago go too; no one build's size sets the bound, so
  selections of different sizes keep each other's sessions. A build that ran nothing kept no
  slot, so it leaves the bound, and its stat of every slot, to the next build that runs one.
- **Integrity.** A snapshot is addressed as a store path, and the seed that restores it hashes its
  file as it unpacks it, against the hash in its row, so one that changed is forgotten and its unit
  runs unseeded; substitution from a cache verifies its hash. A worktree's own session has no store path,
  so the stats of its files are recorded when it's kept, through shikumi-stat's stat cache, and
  checked before it's seeded: a file written, added or removed after the session was kept is a miss.
  Each file is stat'ed once, by the walk that lists it. A keep's stats are timed by one clock file
  the build holds open, stamped and read for each keep, and a check reads the stats alone. A
  session kept in another boot is a miss,
  as the stat cache's rule for a boot says, since an unclean end can tear its files and keep their
  stats. A file changed in the same clock tick its
  stat was recorded in could keep every stat field, so the stat cache's rule for that tick holds
  such a file to its bytes, and a symlink to its target, never what it points at. That catches any
  write to a kept session. It doesn't catch the disk's own corruption, which a snapshot's hash
  doesn't guard against either once it's restored, and nor does Cargo's target directory. rustc
  itself doesn't verify the session it's given, so these checks are the only integrity there is.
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
`SessionKey` for the key. The builder leaves a compile's sessions as rustc left them, with the
environment the compile read beside them. A worktree's sessions are in
`.shikumi/roots/sessions/` beside its root generations. The snapshots are the state database's
`snapshots` table, each a file in the cache's disk tier or a store path, and a build keeps its
units' last ones in its generation.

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
and computes the hash modulo, the output paths, fixed-output paths (flat and recursive sha256) and
the `.drv` file's text-addressed path. A derivation's text is written once on the way to its paths:
the form with its output paths left out is what they're hashed from, and filling them in gives the
`.drv` itself, or, for one with input derivations, the form its dependents hash it through. It also
serializes NARs and computes the content-addressed path of a source from its NAR hash, name and
references, refusing a self-reference. The store transport and the conformance harness take paths
from it and never derive one. The `conformance-*` gate checks compare it with CppNix 2.35.3,
Determinate Nix 3.24.2 and Lix 2.95.4 and 2.96.0, each in a NixOS VM, as [the capability
page](../reference/capabilities.md#store-conformance) lists.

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
the graph, and each of a build's other steps follows [the same rule](#execution). The latency
floor of an edit is then the depth of the edited path times one step's
overhead: the derivation's fixed cost, the re-add, and a validity query. That floor is measured as a
curve over depth.

**Current:** a backend hands the engine a plan, its units and which units each reads, and the
paths its units read that none of them makes, such as packages' sources, and makes a unit's action
once the engine gives it the outputs of the unit's inputs. A build then runs in three steps:

1. The walk starts a unit as soon as the action index has named an output for each of its
   inputs, when the lookup that found the last one answers. The units one answer releases have
   their actions and derivations made side by side on the data-parallel pool and are looked up
   in the index in one read, while the groups other answers released go on.
2. For a build that roots its outputs in a worktree, the [no-op guards](#caches-and-roots), which
   read files and nothing of the store's: when they hold, every unit is reused and the store is
   never opened. Otherwise one hold over the plan's inputs, everything the walk found, and the
   manifests and snapshots the worktree's generations name, which is one batched query; the
   inputs it found missing are added or built beside the units, and a unit waits for them only
   once it would run its program on one. A unit whose output is still
   valid, with all its inputs valid too, is reused, and a no-op roots from that answer without
   asking again.
3. The rest run as dataflow, each unit a task that starts once its own inputs are done. It looks
   itself up again first, since an input it waited for may have given the bytes it had before, which
   is early cutoff, and takes a build slot only to run.

**Build slots go to the critical chain.** A free build slot goes to the waiting unit with the most
work still depending on it, not to the one that asked first. A build's units ask as they become
ready, so a first-come order hands the slot to whichever ready leaf asked first while the unit
heading the costliest chain waits, and that chain's wait is the build's.

A unit's claim is its height in the plan's graph: the summed cost of the units on the costliest
chain of dependents from it to the build's end, itself included, a fused pair's two units each the
taller one's. A unit's cost is its backend's guess before it runs, one where the backend can't
tell; the Rust backend's is [a compile's source files](#rust-unit-cost). That's the critical-path
priority of Hu's list scheduling, weighted, computed once per plan in one reverse pass over its
order, linear in units and edges, with a sum past the claim's range saturating. Cargo instead
weighs a unit by the cost of every transitive dependent it has, a set of them per unit, which grows
with their product on a wide graph (`src/cargo/util/dependency_queue.rs`, `queue_finished` and
`dequeue`, read at Cargo's rust-1.80.0 branch; the pinned 1.99.0's isn't verified).

Across the builds and confirmations on one engine the one that started first is served first, so a
later build never starves an earlier one, and equal claims go by the unit's place in its plan, the
same way every time. A waiter that gives up its place is passed over, and one granted as it gave up
gives the slot back.

**A build slot is the process's alone.** A unit takes its slot just before its program's process
starts, or before its derivation's build, and gives it back when that exits; a fused pair's one
process holds one slot. Everything around the run, working out and seeding its warm state, setting
up its sandbox, waiting for its inputs, and addressing and queueing its output, runs outside any
slot: a slot is a core for a compiler, and nothing that waits on a disk or the daemon may hold one.
That work has its own bound, the engine's room for unit work, twice the slots and granted in the
same order, so lifting it out of the slots can't queue without limit. A unit holds a place in it
only while it does that work: from when it's ready until its setup is done, and again from when its
process exits until its output is queued. It gives the place back as it queues for its build slot,
and holds none while it waits for the slot or while its process runs: a unit set up and waiting, or
compiling, does none of the work the room bounds, and one that kept its place there would keep a
ready unit from its setup until a slot came free. The units set up and waiting for a slot stay
bounded, by admission.

A unit whose process has exited takes its place again ahead of every unit of its build that hasn't
started its setup: its output is what its dependents wait for, so the claim for queueing it goes
first, and within each of the two the critical chain goes first, as it does for a slot.

Admission bounds the units starting and running, a run's, a node's and both units of a fused pair
alike. A unit takes it before its place for unit work, in the same order, and gives it back as its
process exits; a unit that runs no process of its own, a node or a fused pair's metadata unit,
gives it back once its output is written, or named and addressed. A run that has to go again, as
one that ran out of room in memory does on disk, takes it again before its place, in that order.
Admission is four times the slots, so the units started and not past their process, those set up
and waiting for a slot and those compiling among them, are at most twice what unit work's places
alone are. A fused pair's codegen unit takes two in one grant, its own and its metadata unit's,
which goes to the metadata unit with the files it releases: pairs that each held one while they
waited for a second to start could hold every admission.

Admission and the room for unit work are the engine's, shared by every build it runs. The order
across builds is the asking build's start: an earlier build's waiter is granted before a later
one's, but nothing a build already holds is taken back for another. Within one build, the unit with
the most work still depending on it goes first, so the critical chain is never queued behind work
off it.

Waiting for a slot, for the room for unit work and for admission are each their own reason in the
trace: `build-slot`, `unit-work` and `admission`.

Every lookup has a second place to look. A unit whose action exposes more source than its program
reads, as a compile is given its package's whole source, has a source-reads key from its backend:
everything the action names but the source. Each run of it records what it read, in the backend's
words, in the state database's source-reads index under that key, beside its output. A unit's key
is made only once the action index misses it, never on the runtime's thread: a unit the walk didn't
look up makes its derivation, its index lookup, its key and its source-reads lookup in one job on
the data-parallel pool, so it hands back to the runtime's thread once. A lookup the action index
misses takes the newest record under the key whose reads the backend says still hold, and its
output is held and reused like an index hit, though it stands for an action no sandbox ran,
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
  run in its slot. On Linux each run gets its own user, PID, IPC and UTS namespaces and a session
  keyring of its own, and runs in its slot's network namespace, whose loopback stays down; the
  program has no capability over its slot's namespaces, so it can change none of them. Its
  store directory is its slot's view, which holds exactly its declared closure, every mount below
  each input included, bound read-only, an input that's a link shown as that link, and the inputs
  its action names, each also bound read-only at the name the action gives it, as the Rust backend
  names a library for its unit, with every input a node it reads names, through the nodes those
  name in turn; listing the store shows only those. Its `/build` is a fresh tmpfs, the slot's root
  is read-only to it, and what it left in the view beside its output, the view's mode, times,
  attributes and flags included, is put back before the next run. Its output is a directory the
  engine makes in a run directory, in [the memory root](#the-memory-root) or on disk, and binds at
  the output's path in the view for the run, so the program writes it straight there, never into
  the view; after the run the slot checks it's still that bind,
  takes it down, and the output is read there, whatever permissions it left on it, as a daemon
  reads a builder's. Descriptors it would inherit are closed at its exec, and its PID namespace
  dies with it, so nothing it forked outlives it.
- **The view.** A slot's view is a tmpfs the slot's process mounts in its control namespace when
  it starts, at the store's directory under its root, so it reaches the run namespace as every
  bind does, and keeps for the slot's life. The host's filesystems never see it, so binding and
  taking down entries writes nothing to disk, and Shikumi reaches it through a descriptor of a
  detached copy of the same tmpfs, which shows the entries' mountpoints as the empty directories
  and files they are. Its output isn't in it, so what it holds in memory is its entries'
  mountpoints and whatever a program writes in the store directory beside its output, which a
  daemon's builder would leave behind unread: 64 MiB at most, and an inode for each KiB of that,
  which the Rust builder's link leaves nearly all of: rustc works inside the output, or, stopped
  at its metadata, in the run's own `/build`, which goes with the run. A program that writes more
  bytes or more files is refused with ENOSPC, and its unit fails naming the bound it reached
  beside its output. A slot whose view can't mount can't start, as any step of its setup can't,
  and the probe below mounts one as every slot does, so an engine whose views can't mount names
  that step; there's no view on disk to fall back to.
  No other bind may lie in the view, or in any writable bind, since only the view is emptied
  between runs.
- **What a program can still touch.** The view is a writable directory its program owns, so from a
  mount namespace of its own, where an entry's mountpoint is no mountpoint, the program can remove
  or rename that mountpoint, which takes the bind away from the slot's namespaces too; it can do
  the same to its output's bind, which the slot checks after every run, whatever it heard, and
  takes down before the run's scratch, since a view shown in a scratch is the view's peer and the
  scratch's unmount takes the output's bind with it. After a run the slot looks up each entry the
  run bound and checks it's still its bind of its source, and does the same for every one it kept
  if it heard a change; when one isn't, or the output's bind has moved, which leaves the run's
  directory bound in the view under a name the slot never made, the slot starts again with new
  namespaces and a new view, and an unmount it can't make ends it.
- **Hearing a change.** The slot's process watches the view and every directory above it for an
  entry renamed or removed, and its own namespace for a mount leaving. Only an event naming an
  entry or a directory on the way to the view counts, or one saying a watch or events were lost:
  what a program does to its own files there, such as writing its output, isn't a change to an
  entry. Where the watch can't be had, it looks every entry up after every run, and at a user's
  inotify limit the build says which setting to raise.
- **Trees a program wrote.** Whatever Shikumi removes from such a tree, empties of it or copies out
  of it, it walks by descriptor without following a link, so a link the program swapped in leads
  nowhere. Shikumi removes the trees it made itself the same way. The Rust builder removes no tree:
  rustc collects the sessions it replaced itself. The gate's `lint-removal` check holds the walk.
- **Build slots.** A slot keeps one user namespace and two mount namespaces in it for its build,
  and its view: the run namespace a program runs in, and beside it a control namespace where every
  host path still resolves, which makes the binds the run namespace sees. Between runs the slot
  changes the view by the difference in entries, so a path the last run had and this one doesn't
  is gone, and keeps its mountpoints: one an entry the run removes leaves is renamed to the one an
  entry it adds needs, so the view's directory work is a name changed per path that changed. The
  slot's process is the init of a PID namespace of its own, so every process its runs start is
  ended with it, whatever it did to itself, and it dies with Shikumi's process. So a slot ends with
  its build however the build ends, the engine killed outright included, and its view's memory goes
  with the last descriptor of it, once its processes have. A build's end ends its slots together,
  in one job on the blocking pool: every slot's process is ended before any is waited for, and the
  job frees their views as it goes. A slot a unit held as it failed or was dropped ends in a job of
  its own. A run that fails to set up ends its slot at once. It needs Linux 5.12 or later. macOS has no per-unit sandbox, since no Seatbelt
  profile provides one, so there every unit runs as a derivation.
- **Why slots.** Every per-path bind takes the kernel's global mount lock, so binding a run's whole
  closure for every run would serialize every slot's setup on its reach. A slot takes the lock only
  for what changed between its runs, and a ready unit takes the free slot whose last closure
  differs least from its own, compared off the runtime's thread, so the binds and unmounts a run
  pays follow how far its closure is from one a slot already shows. The engine hands it a unit's closure as its entries, the
  difference from the closure the slot's last run had, which it finds by comparing the two in
  order, a path at a time; the slot works out the run from that difference alone, and refuses one
  handed against any run but its last. Clearing what the last run left in the view still reads
  each name there, in memory, since that listing is what finds anything a run left: a watch could
  say where to look, but then what the next run sees would rest on the watch having heard every
  change.
- **What the program sees** is what a daemon's Linux sandbox shows the action's derivation's
  builder: the same arguments and environment with the output at the derivation's own output path,
  `/build` as its working directory, uid 1000 and gid 100, `localhost`, and the daemon's `/etc`
  files. Its supplementary groups are one difference: a daemon's builder has none, and an
  unprivileged sandbox can't drop its caller's, since mapping a group needs `setgroups` denied.
  The jobserver in `CARGO_MAKEFLAGS` is the other, which decides how many threads a program runs,
  never what it writes. The model is one definition in `shikumi-action`, read from CppNix 2.35.3 and
  Lix 2.95.4 and 2.96.0. The conformance checks compare what a program sees under both executors on every
  implementation.
- **An owned run's output is a directory.** The third difference: the owned sandbox makes the
  output before the program starts, an empty directory bound from disk, where a daemon's builder
  starts with nothing there. A program that writes into it, or runs `mkdir -p $out`, sees no
  difference; one that runs `mkdir $out` fails, and one that removes or moves it fails its run,
  since what it wrote then isn't on disk. An action records which it writes, a directory or a
  file, and one that writes a file is built as its own derivation, which the build says. The Rust
  backend's actions all write directories.
- **Availability.** Unprivileged user namespaces aren't everywhere. Ubuntu 24.04 and later restrict
  them through AppArmor by default (`kernel.apparmor_restrict_unprivileged_userns = 1`; 23.10
  shipped it at 0): the namespace is made, but every capability in it is denied. Debian's
  `kernel.unprivileged_userns_clone = 0` and `user.max_user_namespaces = 0` refuse the namespace
  itself. So the engine probes before it relies on the sandbox, by setting one up the way every run
  does, its view included. When it can't start, every unit runs as a derivation, and the engine
  says which setting stopped it and what would lift it, or, when the probe failed before any
  namespace was tried, that no setting is to blame. The view is a tmpfs mounted inside the slot's
  unprivileged user namespace, as the root already is; whether every distribution's policy allows
  that, Ubuntu's AppArmor restriction among them, is unverified until the platform matrix checks
  it.
- **One derivation per unit** is the sandboxed build that makes an output built, and the only kind a
  shared cache or a remote builder sees. Its output is built unless one of its inputs is asserted.
  Batched derivations aren't built.
- **Transport.** Both go through the worker protocol over the local daemon's socket by default. The
  CLI is the conformance oracle. The owned sandbox binds its inputs from this machine's store, so it
  runs against a local daemon only.

**Current:** the action record is `shikumi-action` in `crates/action/`, the sandbox
`shikumi-sandbox` in `crates/sandbox/`, the walk every tree removal and copy-out takes
`shikumi-tree` in `crates/tree/`, the process's descriptor limit and table
`shikumi-descriptors` in `crates/descriptors/`, and the scheduler, both executors, confirmation, the
hand-over and the ingest owner `shikumi-engine` in `crates/engine/`. An owned unit's output stays
where its run wrote it, and its dependents bind it from there. Nothing is added to the store or
recorded in the state database while units run: a gatherer beside the schedule takes each output
as its unit sends it, with what it will record of it, and holds it until every unit is done. The
one exception is a unit built as a derivation, whose daemon reads its inputs from the store: the
gatherer publishes those first, with what they refer to, when it asks, from their run directories,
from the copies [Shikumi's cache](#shikumis-cache) holds, or from the plan's kept inputs, in one
hold and one add, each path after those it refers to. An output is hashed and scanned for
references as it streams from its run directory through a buffer, so no output is ever whole in
memory. A node is staged the same way, and recorded nowhere, since no action made it.

Every build can record a [trace](#contracts) of where its time went. An owned unit's line in it
holds the parts its setup took, from the engine's own steps through the sandbox's either side of
the process's start, and the parts its program's own work around its tool took, as the program
stamped them, each inside the unit's setup and compile spans. The engine's own end, taking the
build apart before its tidy and rooting, is a span of the build's. So is a Rust build's own work
after the engine returns: giving its outputs their stable names in the cache, writing the project
model, naming the caller's variables, installing the executables, and working out what it hands
back.

**The hand-over.** Once its units are done, a build that ran units in the owned sandbox hands what
they made to Shikumi's cache, whether or not it roots in a worktree. It leases the directory it
hands its runs to in the cache's front tier, moves each run directory that staged an output there
by one rename, and then writes, in one transaction, each output's row in the cache with the stats of
its copy as its run left it, its provenance record with the cache as its home, its action index
entry and what its run read. So a row never names a copy that isn't there: a crash before the
transaction leaves bytes no row names, which the cache's sweep removes once the lease is gone. A
path whose row an earlier build left, with the same hash and a copy that still holds its stats,
keeps that row, so two builds that make one output leave one copy, and each is given the copy that
stays. The earlier copies are statted before the transaction, which keeps such a row only if it's
still the one that was statted. A run that failed or gave bytes another run staged first isn't handed over; the build's
directory, with whatever is left in it, is set aside for its engine's remover. The hand-over is one
rename per run and one commit, whatever the outputs weigh.

**The generation.** A build that roots in a worktree works out its generation as
[Caches and roots](#caches-and-roots) says. When the store part, the outputs whose home is the
store and the snapshots that are store paths, is what the generations that stay already root, the
generation is files alone, a link and its local list: the trace's `rooting-files` step. Otherwise
the write adds a manifest and registers the root, which are daemon requests: a `rooting` step.
A build that handed its owner runs' keeps leaves the write to the owner, so the snapshots it
publishes for them go in the generation; otherwise the build writes a files-alone generation
itself, and leaves one that asks the store to the owner, or makes it itself where no owner runs.
Either writer's step says which the write was. The build starts an owner whenever it handed the
cache anything or its runs left sessions to keep.

The build names its set for the owner under `ingest.lock` beside the generations, the lock that
keeps one writer of a worktree's generations at a time; a wait for it is a queue for the `ingest`
resource. A build that writes its own generation takes the same lock, and an earlier build's
named set is older than that write, so it's forgotten. Then the build hands over and returns:

- **Across the exec.** The build starts the owner as `shikumi ingest` in a session of its own, so
  the terminal's Ctrl-C doesn't reach it, and returns without waiting for it. It hands the owner
  everything it holds for it: the worktree's running lock, as its stdin, each run's key's lock, and
  a duplicate of each of the build's hold's daemon connections, each at a descriptor its arguments
  name. The runs' keeps are written to an in-memory file the owner also inherits, since thousands
  of them, each naming two paths, outgrow the length a command line may have. A daemon keeps a
  connection's temporary roots for as long as any process has the connection open, so the
  store-homed outputs the build reused stay held from before the build lets go until the owner has
  held them itself and rooted the generation that names them.

  That rests on two things. Each connection is served by a daemon process of its own, whose
  temporary roots go when the connection ends: CppNix 2.35.3 and Determinate Nix 3.24.2 fork one
  per connection in `src/nix/unix/daemon.cc`, and Lix 2.95.4 and 2.96.0 start a subdaemon per
  connection in `lix/nix/daemon.cc`. And a connection ends only when the last descriptor of its
  socket closes, in whichever process. So the build closes its descriptors without shutting the
  socket down, since a shutdown acts on the socket and would end the owner's connection too. The
  transport's tests hold the second; the conformance runs check a collection right after a
  build's return against each implementation, on NixOS, and elsewhere it's unverified.
- **The owner.** It first keeps the sessions of the runs the build handed it, each in its key's
  slot as a build's keep does, all at once as it starts and beside whatever compiles, letting each
  key's lock go as its slot is kept. Then it writes each session that publishes as a snapshot in
  the cache's disk tier, a NAR in a file, under its key's lock taken again and only while the
  session holds to the stats its keep recorded, hashing it as it writes, and records it there.
  These publishes are steps of [the memory root's upkeep](#the-memory-root) lane, under its upkeep
  lock, so one user's owners never publish at once: they run side by side on the data-parallel
  pool, each started only once a look at the user's build lock finds no build running. One that
  doesn't start, because a build started or another owner's upkeep holds the lane, leaves its
  session kept in its slot, which the worktree's next build seeds from, and no snapshot of it.
  Then it writes the named set's generation, with the snapshots that landed in its local list. Its
  last work is
  [the memory root's upkeep](#the-memory-root), which lands what the front tier holds in the disk
  tier, and the cache's eviction. A run of the next build that wants a key whose keep the owner
  hasn't made yet, in the owner's first moments, finds its lock held and seeds as a run whose key
  another run holds does. Every owner holds `running.lock` beside the generations shared until it
  has written down what it did, and `shikumi ingest --wait` takes it whole first, so a wait returns
  only once each owner's trace is complete. Spawned owners append what they say to `ingest.log`
  beside the generations, started again past 1 MiB.
- **Where no owner can run.** A build that can't start the owner, or can't hand it its hold, as
  over `ssh-ng`, whose connections are an ssh process's pipes and can't be handed on, does the
  owner's work itself before returning, its keeps among it: the same promise, kept slower, not a
  second path. One whose owner couldn't start says why, since the person sees a build that took
  longer.
- **After the owner is killed.** An owner killed before it keeps a run leaves the key's slot as a
  killed run's keep does: the next run of the key finds a session no keep recorded and sets it
  aside, so it costs that run its seed, never a session nobody checked. A named set it didn't
  write stays named for the next writer.
- **Executables.** A build places each executable at a stable path, `.shikumi/bin/<package>/` in
  the worktree, by a link to its output's stable name in the cache, made beside it and renamed over
  what was there, so a program still running from there keeps the file it started from. Where the
  memory filesystem forbids execution, the memory root's mount flag says so, and an executable
  whose copy is in the front tier is placed by a copy instead, which the build says by name. A copy
  keeps a record beside it of the stable name it came from and how the place statted once copied;
  a stable name is its output's content address, so a place that still stats so holds that
  output. It places only what the place doesn't already name, by its link or by that record, and
  removes nothing else, so a package's
  executables an earlier build placed stay. The links and copies go side by side on the blocking
  pool, as many at once as the build's limit on its cores allows. One that can't be placed is
  reported at its stable name with a warning; it fails nothing.
- **The project model.** `rust-project.json` names each output it lists, a package's root, a build
  script's `OUT_DIR` and a proc macro's dylib, by its stable name in the cache, so writing it waits
  for nothing the owner does. A name stays the same while its copy moves between tiers, so the
  model never has to be written again for that. An editor loads a proc macro's dylib as code, so
  where its copy is on a filesystem that runs no programs, the model names a copy of the dylib
  under `.shikumi/proc-macros/` in the worktree instead, which the build says by name.
- **Its trace.** A build's line names the outputs it handed the cache, in `handed`, the store paths
  its walk's hold named, in `held`, and the store part of a generation it wrote, in `rooted`, so a
  reader can check that none of them is an output whose home is the cache. An owner a build started
  writes its own trace beside the build's, with `.ingest` appended to its name. Its line names the
  store part of the generation it wrote, in `rooted`, and counts what the sessions it kept for the
  build reused and, in `copied`, the output and snapshot bytes it copied to the disk tier. The build's line counts only the sessions it kept itself, so the
  build reused the sum of the two. `shikumi ingest --wait` returns once the worktree's owners are
  done, doing the owner's work if none is at it, and writes its trace with `.wait` appended; the
  benchmark harness waits on it outside a build's timer, recording the wait beside the row, and adds
  the owner's count to the build's. `OwnerTrace` in `shikumi-rust` names both.

Each build's run directories are in one directory of the build's own, and a dependent binds an
output from its run directory, under a lease its run holds until its process exits. A build that
fails or is dropped removes what's left of its directories once it's done.

**One rule.** Nothing on a command's wall path waits on store work whose size grows with what the
build made. A build asks the daemon only about store paths: its toolchain, its added inputs, its
derivations, the outputs whose home is the store, and, at a generation write whose store part
changed, the store tree and the root. An output the owned sandbox made is found, bound, placed and
kept live through Shikumi's own records. So no build waits for its outputs to reach the store, and
the machine doesn't ingest outputs nobody asked the store for. File work of Shikumi's own beside a
compiler is what a unit's start and its output's return need: making its run directory, binding its
session at `/build/incremental` and its inputs, emptying the slot's view of the last run's
mountpoints, reclaiming the output, copying out a released metadata file, addressing it and staging
it. The hand-over, the state database's records and the warm finish all come once every unit is
done. The owner's keep of each run is made as soon as the owner starts, beside whatever compiles: a
key still held when the next build seeds sends that build's run to a directory of its own, seeded
slowly and kept at that build's end, while a keep only removes the slot's seed record and records
the stats of the slot's files. Any filesystem's locks slow a compiler that shares them with a
writer, as btrfs's tree locks and rename mutex were measured slowing rustc, so the owner's copies to
the disk tier run in the upkeep lane, only while none of the user's builds does.

**A build asked to stop.** The first Ctrl-C asks a build to stop: its compilers are killed at once,
and then, with nothing compiling, it saves what it had finished, handing its outputs to the cache
and keeping the sessions they left, before it says it was interrupted. It writes no generation,
since it didn't finish its plan; the next build finds what it saved through the action index and
reuses it. A second Ctrl-C ends the build without saving: its processes are killed and its
connections closed, as cancellation always ends what a build owns. A build killed outright, or by
a power loss, loses that build's unsaved work and nothing else: a row is written only after its
copy is in the front tier, so none is left without its bytes, and the next build runs the lost
units again.

Each path's references are asked of the store once, by whichever unit needs them
first, and kept, each path named by a dense id. An input path's closure is kept too, once a unit has
made it, so a unit's closure is the union of its inputs' kept closures. The union is made without the
table's lock, and when one input's closure covers the rest it's that closure itself, shared. A
recorded path naming different references clears the kept closures, which are made again on next use.

Each engine's builds' directories, slot views and jobservers are in a directory of its own in the
work directory, named for that engine alone, since a pid is reused and repeats across PID namespaces. A
lock beside it is held while anything of the engine's may write there. The directory and its lock
go when the engine ends, and the next engine to start removes those of every engine whose lock it
can take, one that was killed among them.

**No wait without a reason.** A step starts as soon as the data it needs exists. It may wait for
only two kinds of reason: data it needs from another step, or a bounded resource that's full, such
as every core busy, every pooled connection in use, the state database's write lock, a build slot,
the room for unit work, admission, a session's lock, the build's quiet, which work that waits for
the last compiler to end queues for, the worktree's ingest lock, or one chunk of [the memory
root's](#the-memory-root) upkeep. A step that takes two
resources in turn, as a run takes its slot and then a token, asks for the second once the first is
granted. Independent work runs at
the same time, I/O on the runtime and CPU work on the data-parallel pool: a build reads its options,
opens its state, adds the sources the store lacks and has to hold, seeds a unit's session, tidies
the sessions and roots its outputs each beside whatever doesn't need it, the rooting's work handed
to the pool before the tidy's job starts. Every step in the build's
trace records what released it, from that closed set, so a wait nobody wrote down shows as a step
that started later than its reasons allow by more than the bound, once the time its runtime
thread spent waiting for a CPU across that stretch is taken off, since that wait is the
machine's, not the build's. A stretch whose trace read no counters at both ends is judged whole.
The benchmark harness fails a measured build for such a step, and an engine test in the gate plants, as work holding the runtime's thread while a step could
start, and finds named. A wait inside a step, such as a hold waiting for a pooled connection, is
that step's cost. Nothing a build is done reading is freed on the runtime's thread: what the walk
made of each unit and the plan's graph go back to the build's caller, and however the caller lets go
of them, the data-parallel pool frees them; `shikumi build`, which exits once it has reported,
leaves them to the process's end. What's left of each run's warm directory once the build has
handed its keep to the worktree's owner, which grows with the unit's session, the pool frees
beside the hand-over, and the build gives back its leftovers once that's done, since a leftover
still placed goes to them as it's dropped. Neither touches what the hand-over reads, so
both run beside it, and both have ended before the build is taken apart, so every one is gone
while the build lives. What a build's rooting names grows with its outputs and what the worktree
held, so it's worked out on the data-parallel pool, never on the runtime's thread. It asks the
store nothing, so the trace counts it as the build's `results` work: only a generation written
through the store is a `rooting` step.

A build holds open more descriptors the larger its workspace: several thousand for the largest
workspace Shikumi is designed for, past the soft limit of 1024 a login session or a service is
usually given. So `shikumi build` raises its soft limit on open descriptors to its hard limit as it
starts, and `shikumi ingest` does the same, since an owner holds open what a build handed it beside
its own work. Every program the build starts that doesn't set its own limit, the slot's processes'
programs among them, gets back the soft limit the build was started with, so a tool sees what it
would under Cargo. `shikumi ingest` sets its own, so the owner and the remover are started without
it, and the build passes them the limit it was started with in their environment, so the programs
the owner starts get back the session's limit rather than the build's raised one. `shikumi-descriptors` in `crates/descriptors/` makes every command the process starts and holds
the list of programs that set their own limit, and the gate's spawn check refuses a command made
anywhere else, so none can miss it. Giving a limit back takes a hook between fork and exec, so std
forks the build to start such a program rather than spawning it; the build's own programs start
while it plans, at its smallest. The owner needs a hook of its own, to start its session and keep
the descriptors the build hands it, so it's forked at the build's end whatever its limit. [The
descriptor table record](../records/descriptor-table.md) has what each start costs. A limit that
can't be raised, under a hard limit of 1024 or a container that refuses it, leaves the build at the
limit it started with, and a build that then runs out fails saying the limit, the hard limit and how
to raise it.

With the limit raised, `shikumi build` grows its process's descriptor table once, before anything
starts a thread: the data-parallel pool starts its threads as soon as its size is set, so the
growth comes first, then the pool, then the async runtime. Linux grows a table that threads share
only after an RCU grace period, and every other thread opening a descriptor waits for that growth,
so a table that grows under load stalls the runtime's thread for a grace period, and every task it
drives with it. A table grown while the process is alone waits for none, and the kernel never
shrinks it. Its size is one bound, not a model of the build: what a build holds open grows with its
workspace's crates and its slots, and the bound is several times what the largest workspace Shikumi
is designed for holds open, at a cost of about half a MiB of kernel memory. [The descriptor table
record](../records/descriptor-table.md) has the counts. The soft limit caps it.

The same releases give a build's critical path: from the step that ended last, back through
whatever released each step last. The compiler's and the linker's own runs along it, inside each
compile or link step from the tool's start to its exit, are the floor a build's wall time is held
to, since nothing Shikumi does around them makes them shorter; the rest of each such step is the
program's own work around its tool. The rest of the path is what Shikumi adds, each stretch a
step, a full resource or a wait no trace says, and the benchmark harness names it.

A step queued for its resources in the order it asked for them, as a unit asks for admission and,
once admitted, for its place for unit work. Each of those waits runs from its own ask, or from the
grant before it if that came later, to its grant, so a resource is charged only for the time the step
waited on it. Time after what released the step and before it asked for anything is in no queue, and
the path counts it as unasked.

A wait on the path for a full resource counts as what the resource's holders were doing over it.
Each unit's line records every resource it held, from grant to release: its build slot, room
for unit work and admission as their permits are given back, a fused pair's metadata admission on
its codegen unit's line until it's handed over, a jobserver token or a thread of
the data-parallel pool for as long as it ran on one, and the build's quiet for as long as its task
ran, since the quiet waits for every unit to be done. The build's own steps that still run then hold the quiet
too. A queue's `held-by` is a hold as well: the step it names held the resource over the times it
gives, doing that step's work, so a batch's wait for the state database's write lock counts as the
writes of the batches before it. A hold several queues name counts once. Each instant of the wait is shared evenly among the holders at that instant, and each share
goes to what its holder was doing: its tool running, its program around the tool, its sandbox's
setup, Shikumi's file work, the daemon's work, Shikumi's work in memory, or nothing. A thread of
the data-parallel pool records which it is, so a wait for one also counts the pool handing out
work: on a thread, from a group's submit to its first item there, between its items, and until the
waiting item starts on it. An instant no recorded hold covers stays a wait for the resource, so the
parts of each wait sum to it and the path still sums to the build's wall time. A step that starts
within the scheduling bound of what released it waited for the runtime to get to it, which the path
counts as the runtime between steps; one that starts later waited for something no trace says.
Where the benchmark harness timed them, the time after the last step is the command writing its own
trace, which it does before it returns, then its report, up to its last output, then its teardown
and exit.

**Fused pairs.** A backend can pair a metadata unit with its codegen unit when the codegen unit's
program writes, part way through, exactly what the metadata unit's would. The owned sandbox then
runs the pair as one process: the metadata unit is done once the program says its file is written,
which is copied out while the process goes on, and its dependents start then. The release is
timed when the sandbox read that line, which is before it saw the program end, however late the
engine gets to it. The engine checks every
pair once, with the plan: a codegen unit may read only what its metadata unit reads, never its
metadata unit's own output. The pair's two tasks start together and settle which runs. When both
have to, the codegen unit's task runs the process and holds its one build slot until the process
exits, so dropping the build stops the process whichever unit is done. When one side's output is
reused, the other runs alone, and the trace says for every unit whether it ran fused. One derivation
per unit always runs the two apart, and an asserted metadata output is confirmed on its own bytes.

**One jobserver.** The owned sandbox's programs and their threads share one pool of tokens, a token
per core, as Cargo and its rustc processes share theirs. Each program takes a token before it starts
and rustc takes one for each codegen thread beyond its own. A program whose backend says it takes its
tool's token itself, as the Rust builder does, starts without one: it takes one from the pool just
before rustc, a build script or any program it runs starts, and gives it back when that exits, as a
make job does for each child. So the slot's setup and the builder's own work around its tool hold a
build slot but no core. The pool is a named FIFO, GNU make's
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
own client sends them, the first time a derivation build on this machine needs them, beside that
build's `.drv` being added. A daemon reached over `ssh-ng` builds on its own machine, whose cores
this machine's count says nothing about, so its builds are told nothing, and its own `cores` and
every other setting decide.

The choice rests on the overhead fixture's numbers. The owned sandbox adds 0.64 to 0.90 ms per unit and
1.2 to 1.8 ms per graph level, against 33 to 75 ms per level for one derivation per unit. The rest of
the gap on an edit to a crate many others depend on is pipelining, which fused pairs give: a crate's
dependents start on its metadata while its codegen runs.

### The memory root

The file work around a compiler, a run's directory, its session's bind and keep, a hand-over's
moves, lands on whatever filesystem those directories are on, and a compiler beside it shares that
filesystem's locks. So on Linux a build works in the user's memory root when it can:
`/dev/shm/shikumi-<uid>`, a directory of the user's own, closed to everyone else, on the memory
filesystem the kernel mounts there. It's the front tier of [Shikumi's cache](#shikumis-cache).
`shikumi-state`'s `memory` module owns where things go and the root's records; the engine's
`upkeep` module keeps the root within its bound and lands the front tier in the disk tier.

| What | In memory | On disk |
| --- | --- | --- |
| A worktree's sessions | a directory of its own under the root, the worktree's sessions path a link to it | at the sessions path itself |
| A build's run directories | the state directory's engine directory under the root | the state directory's `engine/` |
| Outputs a build hands the cache | the state directory's handed directory under the root | the state directory's `handed/` |

A run's output moves into the hand-over's directory by a rename, so the handed directory is on the
filesystem the run worked on. A session reaches its run by a bind at `/build/incremental`, so a run
can work on disk while its session stays in memory.

**What memory may hold.** It goes with the machine's power, so only what's scratch or redone goes
there. A run directory is scratch. An output in the front tier that's gone fails the stat its row is
checked by, as any copy whose bytes aren't there does, and its unit runs again. A session that's
gone is seeded from its snapshot, or from an empty start. A restart empties the root and leaves each
worktree's link: the next build makes the directory again, empty.

**Placement.** Every build of the user holds the user's build lock, `.building`, shared from its
placement to its return. It's in the memory root, at the path the user's uid fixes, and where
there's no memory root it's in [Shikumi's cache](#shikumis-cache), beside the upkeep's lock, so
the owner's landing yields to builds either way; taking it is a wait of its own in the build's trace, for the
`memory-upkeep` resource, since only the upkeep below takes it whole, a chunk at a time. The lock
is taken in turns, so a build waits for the chunk in progress and never for the ones after it,
however soon the upkeep asks again; why a bare lock can't promise that, and how a queue lock
beside it does, is in `shikumi-state`'s `turns` module. The engine's `lane` module is the one
shape for work beside such a lock's sharers, which the upkeep and the ingest owner both use: a
chunk at a time with the lock held whole, or, for work that may not run beside a sharer at all, a
step at a time with a look at the lock before each. The build then reads what's free. The reserve
is 2 GiB, free on the memory filesystem and in the machine's `MemAvailable` both. A worktree's
first build puts its sessions in memory if the reserve holds, and on disk otherwise. A worktree in
memory whose build starts under the reserve keeps its sessions there, within the bound below, and
the build works on disk from its first run: its run directories, and so the outputs it hands the
cache, go to the state directory's directories on disk, and each run reaches its session in memory
through its bind. Each build writes when it started into its
worktree's record in the root. The build's trace says where its work was in its build line's
`memory`: `used`, `filled`, `short`, `bound` or `no-filesystem`, as the trace's schema defines them.

**The bound.** The user's worktrees' sessions in memory together stay within a quarter of the
memory filesystem's size and an eighth of `MemTotal`, whichever is less, read from the machine each
time, so nothing configures it. A worktree's owner measures its sessions after each handover and
writes the size into its record. Run directories and the front tier's outputs aren't in the bound:
placement reads the memory filesystem's free space before each run, which counts what the front
tier holds for every worktree of the user, and the owner's landing empties the front tier. Each
user has a
bound of their own; several users on one machine aren't capped together, and the reserve is what
protects the machine.

**A filesystem that fills.** Before each run's directory is made, the build reads the memory
filesystem's free space: below a run's room, 256 MiB or half the filesystem's size, whichever is
less, a run's directory goes to the engine's directory on disk, which the engine claimed beside the
memory one when it started. A run in memory that fails runs again on disk, once, when its own error
says `No space left on device`, or the memory filesystem has less free than a run's room as it
fails. That text is the C library's in the C
locale, which every program in the owned sandbox runs in: its environment names no locale, and its
view holds no locale data. A compile error the run would have hit anyway, caught by the free-space
reading, costs one run on disk that fails the same way, with its own diagnostics; the failed run in
memory leaves no record, and its directory goes with the build's. Either reading fills the build's
memory: every run that starts after it goes to disk, and its hand-over moves those outputs into the
handed directory on disk. The next build decides afresh. Sessions keep their place in memory: a
run on disk works in its key's slot there all the same, through its bind, and keeps its session
there. The unit's trace line says it ran again, and which reading said so, in `ran_out`. A fused pair whose
process failed that way releases nothing, and its metadata unit runs alone, on disk.

A session write fills the memory filesystem too, whether the build's runs are on disk from its
start, as a build under the reserve's are, or went there once it filled. A run whose session in
its key's slot fails by the same two readings, taken on the session's filesystem, runs again once
with a session of its own on disk, unseeded, which goes once the run is done and leaves no
session to keep. Its unit's trace line says so in `session_ran_out`. The failed run's session goes
back to the worktree as any failed compile's does, minus the sessions rustc left unfinished: rustc
removes those only as a later compile finishes, so one left in a full slot would keep the
filesystem full until then. A session on disk that fails this way runs nothing again, since a
session of the run's own would be on the same filesystem.

**The upkeep.** A worktree's ingest owner keeps the root as its last work, while it still holds
`running.lock`, so a wait for the owners waits for it too. One upkeep runs at a time, under the
root's `.upkeep` lock; an owner that finds it held leaves the work to that one. It holds the
user's build lock whole only for what a build could see half made: the sweep taking what serves
nothing out of use, a move's target made, and a move's land, each one short step, so a build that
starts meanwhile waits for one of those at most. Each build holds the lock for its whole run, and
the kernel gives a waiting whole lock no turn before new shared ones, so builds that overlap leave
no gap at all: the upkeep looks for one for `GAP`, in the engine's `upkeep` module, each time it
needs the lock, and past that says so and leaves the rest to a later owner, a move it began
dropped.

Everything else, the measure's reads, a move's copy and the removal of every tree no build can
reach, holds no lock and runs only while none of the user's builds does, in any worktree. Before
each step, one file read, copied or removed, it looks at the build lock without waiting, as the
`lane` module's quiet steps do; a build that went on past `PATIENCE` counts as running. The upkeep
then stops, says where, and leaves the rest to a later owner. So a build never waits on that
work, and the one step in progress as it starts is the only one beside its compilers. In order:

1. **The sweep.** A directory under the root whose worktree's link is gone or leads elsewhere, or
   whose state directory is gone, is taken out of use and removed, with its record; so is a record
   of a worktree on disk that's gone. With them goes what a move that stopped part way left: a copy
   in memory of a worktree still on disk, taken out of use with the rest, and beside a worktree's
   sessions on disk a copy out of memory that didn't land or the sessions a move in replaced,
   found outside the build lock, since no build reaches them. No move is under way while the
   upkeep's lock is held, so none of these serves anything, and the sweep is their one remover:
   the bound runs only after a sweep that finished. What a sweep took out and didn't finish
   removing goes with the next. The sweep also runs alone, under the same locks, where worktrees
   are deleted with no owner due after them: the benchmark harness runs it as each job's trees
   go.
2. **The measure.** The owner's worktree's sessions, wherever they are, by the bytes they take. A
   measure that stops leaves the size the last one wrote.
3. **The bound.** It counts the worktrees in memory and the owner's own, wherever that is. A
   worktree on disk claims no share until its own owner runs. They're kept most recently built
   first, each while the sizes kept so far and its own fit. What's in memory past the bound on its
   own goes out to disk, least recently built first, as after the bound shrank. The owner's own
   worktree, on disk, claims its place by recency too, and moves in once it fits and the reserve
   still holds with it in, on the memory filesystem and in `MemAvailable` both, since a memory
   filesystem's pages are memory the machine can't reclaim. What would go out only to make it room
   goes only if that move in would then pass the reserve's check, counting the room the evictions
   free: nothing is evicted for a move in that won't land.
4. **The landing.** The outputs the front tier holds are copied to the cache's disk tier, a batch a
   step, as [Shikumi's cache](#shikumis-cache) says, and each front-tier copy removed once it's
   recorded there. A disk tier that's full leaves the rest in the front tier and names the
   filesystem.
5. **The eviction.** The cache's least recently used outputs past its bound are let go, one a step,
   as [Shikumi's cache](#shikumis-cache) says.
6. **The cache's sweep.** What a landing that stopped left, a temporary copy or a stable name no row
   names, and each build's directory in the front tier that no row names and no hand-over holds.

A move copies each slot to the other filesystem. Each source file is checked against the stats
the slot was kept with before it's copied, and its stat is taken again after: a stat holds the
file's size, times to the nanosecond, inode, device and mode, and any write moves its ctime, so a
write before the copy fails the first check and a write during it the second, while a write after
it leaves a copy of the version that was kept. The copy's own stat is taken once it's written.
Once the slot's last file is copied and none was added or lost, it records the stats of the copy,
since a stat names its file's inode and device, which a move between filesystems changes. A slot
that doesn't check out isn't copied, and costs its key a seed from its snapshot. The copy takes the old one's place, under the build lock, only if no build of the worktree
started since the move began, which its record says; otherwise it's dropped, and the next owner
tries again. What's removed after, the sessions the copy replaced or the copy that didn't land, no
build can reach: the land swapped them out holding the build lock whole, so every build placed on
them had returned, and a build that places itself now finds the copy.

A move that stops for a build, or finds no gap to land in, leaves its copy for the next sweep. A
move in's copy left in memory holds no more than the move would have if it had landed: it started
only once the reserve held with the whole worktree in, so the memory filesystem and the machine
keep the reserve around it, and the next build's placement reads them as it reads any other. The
bound doesn't count it, and doesn't need to, since the next upkeep sweeps it before its bound
runs, and no bound runs after a sweep that didn't finish, so no second copy is made beside it.

**What it never touches.** The root is found only if it's a directory the user owns, closed to
everyone else, so nothing of another user's is read or removed. A move lands only if no build of
its worktree started, and a slot lands only if every file of it read as it was kept, before and
after its copy.

**With the one rule.** [The rule](#execution) counts the file work a unit's start and its
output's return need, wherever it lands: making a run's directory in memory or on disk, binding its
session, and handing its output back. The memory root changes which filesystem that work is on,
not what it is. Placement comes before any unit starts. The owner's keeps are made as the owner
starts, beside whatever compiles. The upkeep keeps every build of the user's, other worktrees'
included, from waiting on it: its steps that hold the build lock are short and wait for a gap, and
the rest, the landing's copies and the eviction among them, stops at the first look that finds a build running. What
overlaps a build's compilers is the one step in progress as it started, and that step finishes
beside the build rather than in its wait, since the filesystem can hold one write for as long as a
commit takes.

**Where it runs.** The memory filesystem at `/dev/shm`, its size and its limits are verified on
NixOS only, where it's mounted without `noexec`. The root reads the filesystem's mount flags, and
where it forbids execution, executables and proc macros' dylibs are placed by copy, as
[Execution](#execution) says; a
test with the flag planted and one that mounts a `noexec` tmpfs in a namespace hold that read. Elsewhere, such as another distribution, a container whose `/dev/shm` is small, or
macOS, which has none, the root fails its check or the reserve, and builds work on disk. That's
unverified: a run on another distribution and in a container would verify it.

### Shikumi's cache

The outputs the owned sandbox makes, and the session snapshots its runs publish, live in a cache of
Shikumi's own, one per user, which a build reads and writes without the daemon. The store keeps
what Nix builds and what something asks the store for. Every cached output is still addressed as a
store path, so a cached output and its store copy, when it has one, are the same bytes under the
same name. `CacheDir` in `shikumi-state` owns the layout, and the engine's `cache` module owns what
happens there.

```mermaid
graph LR
  run["run directory"] -->|hand-over, a rename| front["front tier<br/>handed/ in the memory root"]
  front -->|owner's landing: copy, hash, sync, rename| disk["disk tier<br/>named/&lt;base&gt;"]
  front -.->|until landed: a link| disk
  disk -->|eviction, if the store holds it| store["the store's copy"]
  front -->|asked for: a publish| store
  disk -->|asked for: a publish| store
```

| Part | Where | What it holds |
| --- | --- | --- |
| Front tier | the state directory's `handed/`, in the memory root when the run was | each build's run directories, moved whole at its hand-over, until the owner lands them |
| Disk tier | `$XDG_CACHE_HOME/shikumi/outputs-v1/named/` | one entry per path, at its stable name: a landed copy, a snapshot's NAR file, or a link to the front tier's copy |
| Leases | `outputs-v1/leases/` | one locked file per reader, listing what it reads |
| Locks | `outputs-v1/locks/` | one lock per path, held to land it or make its name |
| Landing | `outputs-v1/landing/` | copies and names being made, under temporary names |
| Rows | the state database's `cached` table | per path: its kind, NAR hash and size, references, the stats of its copy, and its front-tier copy until it lands |

**One home per output.** An output's provenance record names its home, the cache or the store,
and a build looks in that one place. One read of the state database resolves it for every reader,
the walk and the warm manifest's refresh alike: the record's home where there's a record, and
otherwise the cache where the path has a row, as a node or a snapshot does, and the store where it
doesn't. The hand-over writes the cache; the derivation executor, a
confirmation among its builds, writes the store; a record from before the cache reads as the store,
as does an action row whose output has no record, so a worktree built before it needs no import. A
home changes only by eviction of an output the store holds, or by a confirmation, which makes the
built output the one the index names. While the home is the cache, a copy in the store is an
export: the store takes it only if its bytes give the hash it was addressed with, and nothing reads
it as the record. A found output whose home is the cache is usable when its row's copy holds its
recorded stats, which costs a stat; one whose home is the store is usable when the build's hold
says it's valid, in the request the build makes for its inputs anyway. The warm manifest's refresh,
and the walk's forgetting of a row whose output it couldn't use, ask the store only about
store-homed outputs: a cache-homed row goes only at eviction.

**Stable names.** Everything outside a build that names an output names its stable name in the disk
tier: an executable's place under `.shikumi/bin`, and the paths a project model lists. It's made
when something outside a build names the output, as a link to the front tier's copy, and becomes
the landed copy itself when the owner lands it, by a rename a reader never sees half done. The name
is the output's store path's base name, so a path an editor holds never comes to mean other bytes.
Two builds that name one path take its lock and name it once.

**Trust.** A copy is checked before anything rests on it. Bound from either tier, its stats are
checked against its row first: a stat holds a file's size, times to the nanosecond, inode, device
and mode, and any write moves its ctime, so a copy written since its row fails and its unit runs
again. A landing hashes the copy as it makes it, against the hash the output was addressed with. A
seed hashes a snapshot's file as it unpacks it, against the hash in its row, and a mismatch forgets
the snapshot and the unit goes on unseeded. "The cache never lies" holds as before: a local output
is asserted, stays on the machine, and nothing local is shared.

**Leases.** Each reader of the cache holds one lease, which grows as it reads: a build's walk and
every lookup its units make add to the build's, which it holds until its units are done, and a
publish or a seed holds one of its own while it reads. A hand-over leases its own directory in the
front tier until its rows are in. A lease is one file for its holder, listing what it holds, locked
before it's renamed into `leases/`, so a lease found there is whole, and one whose lock is free was
left by a holder that's gone and is removed. A reader reads its rows, and adds the paths that have
one to its lease, under the leases directory's shared lock; every release of a copy, a landing's
rename and record or an eviction's forget, happens under its whole lock with the live leases read.
So a release either comes first and the reader finds where the copy went, or sees the lease and
keeps the copy the reader found. A copy a lease names isn't landed or evicted; a later owner tries
again.

**Landing.** The owner lands the front tier's outputs in the disk tier as part of [the memory root's
upkeep](#the-memory-root), in its lane, a batch a step, one output for each of the data-parallel
pool's threads, only while none of the user's builds runs. With no memory root the front tier is
on disk, and the upkeep does only this, the eviction and the cache's sweep, under the build lock
and upkeep lock the cache holds then, so every output still ends in the disk tier, under its bound,
and one user's owners never land at once. Under the batch's paths' locks it reads their rows again;
then, side by side, it checks each copy's stats and copies it under a temporary name in a
directory of its own in `landing/`, while hashing it, a tree by streaming its NAR into a restore
of it. A writer's directory there is locked while the writer lives, and made under a lock the
cache's sweep takes whole, so the sweep never takes what a live writer is making. It syncs the
filesystem once, renames each copy to its stable name, syncs the names directory so the renames
are on disk, and only then records the batch landed, in one commit, and removes the front-tier
copies. A crash before the rename leaves a temporary name no row points at,
and one between the rename and the record leaves a stable name no row points at: the cache's sweep
removes both, so no crash leaves a row without its bytes. Every copy reaches its stable name the
same way, a snapshot's file and a name's link included, and only once what a row will name is
synced. A copy whose stats or hash don't hold is
forgotten, and its unit runs again where a build wants it. A disk tier that fills leaves the rest in
the front tier, names the filesystem, and fails nothing; a later owner tries again. Under builds
that run back to back the landing doesn't happen, so the front tier holds more for longer, and a
restart in that stretch loses what hadn't landed, which costs those units a run.

**Snapshots** are files in the disk tier: a run's session is written as a NAR under a temporary
name, hashed as it's written, synced and renamed to its stable name, and its row goes in before its
snapshot record, so a recorded snapshot always has its file. A seed reads it straight from there,
with no daemon request.

**Eviction** is the owner's last work, in the upkeep's lane. The owner plans it before the upkeep
starts, over what has landed in the disk tier: a copy still in the front tier is memory's, and
neither counts against the disk tier's bound nor goes. The bound is read from the machine, the
smaller of a tenth of its filesystem's size and half of what's free there counting the disk tier's
own bytes as free, so the cache isn't what fills a disk and the bound doesn't fall as the cache
grows. Past it, the least recently used paths are chosen first, by the times in the state
database, which the hand-over writes for what a build made and an edit's build for what it reused
from the cache. A no-op writes none: what it reuses is in its worktree's newest generation, which
eviction never takes. Never one a registered worktree's kept generations, or the set a build named
for its owner, list as local, and the store is asked which of them it holds. A planning that fails
costs the owner its eviction and nothing else. The lane then lets each go, one a step, only while
none of the user's builds runs, and never one a live lease names. Each step takes its path's lock
and reads it again first: a row that changed, a use since the plan, or a generation or named set
that lists it now leaves it for a later owner to weigh. An
evicted path the store holds becomes the store's: its record stays and names the store. Any other
is forgotten with the action rows naming it. Every build registers its worktree in the state
database, beside its sandbox setup and its units, since what the registration guards is the
build's roots: the engine waits for it to land just before it writes them, and a registration
that fails fails the build with nothing rooted. A worktree whose generations directory is gone
leaves the registry at the next eviction's plan. What the kept generations alone keep past the bound is said by name, and fails
nothing.

**Publishing.** The store is filled when something asks it for a store path, and only with what it
asked for: a unit built as a derivation, for its inputs, and a confirmation, for its derivation's
input sources, each published from its copy with what it refers to, every path after those it
refers to, under a lease while it's read. The push path uploads built outputs only, so it needs
nothing asserted.

**The sweep.** The owner removes what no row needs: what a writer that's gone left in `landing/`,
a stable name no row names, and each build's directory in the front tier that holds no copy a row
names and that no hand-over's lease holds. Writers work outside the lane, another worktree's
owner publishing a snapshot and a build making a name or a lease among them, so the sweep passes
over a writer's directory whose lock is held, and judges a stable name only under its path's lock,
taken without waiting, reading its row again there: a name being put and recorded is under that
lock. It lists the directories first, then reads the leases, then the rows, so a directory a build
is handing over is either leased still or named by its rows.

**Scale.** A build's reads of the cache are a row lookup per found path and a stat walk of its
copy, on the data-parallel pool, so they grow with what the build reuses, all under one lease file.
A hand-over is one rename per run directory and one commit, the earlier copies it keeps statted
before that commit. A landing finds what to land through an index on the front tier's copies, so
it grows with what's waiting rather than with the cache, and copies and hashes each byte once,
a batch across the pool with one sync and one commit. An eviction reads each row's path, size and
copy once and sorts the candidates, linear in rows with a log factor.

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
long-lived connections and one set of build slots. It doesn't rely on the daemon's `max-jobs`, which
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
  whichever executor ran it, in the state database. It's a hint: what decides is the output's home,
  a stat of the cache's copy or a hold of the store's, as [Shikumi's cache](#shikumis-cache) says. A
  store-homed row whose output the store has lost goes at the warm manifest's next refresh. The
  binary cache side is a target.
- **GC roots.** Each build's generation is identified by one manifest path computed over its whole
  live set, the outputs the store is home to and those the cache is home to alike, which needs no
  store call. What's added to the store and rooted is a second tree over the store part only: the
  outputs whose home is the store and the snapshots that are store paths. The worktree roots it at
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
    link, and the generation's identity and the paths it holds locally in a second, both written
    before the link, so the next build, a no-op among them, finds them without the store; a
    generation without them roots none, and the next build lists them again. A dropped
    generation's lists go with its link, and what they listed stops being live.
  - A generation whose store tree's top is the newest generation's, and whose root over the tops
    that stay is the root the link names, is written by files alone: a link to the same manifest
    and its lists, and an older generation dropped by removing its link and its lists. Telling
    takes two computed paths and two links read. The trace says which a write was, `rooting-files`
    or `rooting`. A write that changes the store part adds the store tree and registers the root,
    and a build that leaves its runs' keeps to the worktree's ingest owner leaves that write to it
    too: it names its set beside the generations, and the owner writes it, with the snapshots it
    published for the build. `ingest.lock` keeps one writer at a time, as [Execution](#execution)
    says. `PendingGeneration` in `shikumi-outputs` reads the named set.
  - A worktree moved or copied keeps its links, but the daemon's registration of its root names
    where the link was made, so the next collection would drop it and take what it roots. A build
    whose set is unchanged registers the root again when the registration doesn't point back.
  - **The no-op guards.** A build that roots its outputs decides from files whether it needs the
    daemon at all: the store is the local daemon's, at the store directory its files are in; the
    plan came from its cache; the generations' links and the root name manifests on disk, and the
    root names exactly the kept generations; every unit was found, and their outputs with the
    snapshots `Rooted` keeps are the newest generation's set, its identity and its local list
    included; the daemon's registration of the root points back at its link; and every path of
    that set is on disk, in the store or, for one the cache holds, at its copy. `Guard` in
    `shikumi-outputs` is their one definition. They read links, the generation's lists and stat
    paths, never the store's database. They're worth their checks because a connection costs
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
  and every action row's output whose home is the store in one batched check under one hold, and
  drops the warm rows and action rows whose output is gone in one transaction; a cache-homed row
  goes only at [the cache's eviction](#shikumis-cache). Action outputs it finds valid stay in the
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
  provenance records with each output's home, the local action index and source-reads index, the
  warm manifest's times, the snapshots of incremental sessions, Shikumi's cache's rows and the
  registry of the user's worktrees.
  - It's SQLite in WAL mode, so reads run beside a write. Every write transaction starts with
    `BEGIN IMMEDIATE`, taking the write lock before it reads, so two commands can't both read a
    value and lose one's update. A transaction that finds another command holding the lock waits
    for it.
  - A commit's durability is a property of what it wrote, each kind of write declaring what losing
    it costs. A commit carrying a provenance record waits for the disk before anyone hears it
    committed: a path the push only reaches passes with no record, and a derivation built from an
    input with no record is recorded built, so a record lost to a power cut while the daemon's
    registration survives would let an asserted output's bytes reach a shared cache. A commit of
    writes whose loss is a miss, an index entry, a source-reads refresh or the warm manifest's
    times, doesn't wait: the database runs `synchronous=NORMAL`, whose WAL keeps it whole and can
    lose only the last commits, and a durable commit syncs the WAL, which makes every earlier
    commit durable with it. A group mixing both waits. A reused source-reads record is refreshed
    only once it's older than a quarter of its expiry, once per build, so most builds that reuse
    one write nothing.
  - A process's writes have one owner, its committer: a thread with its own connection that takes
    every write queued for it into one transaction, each under a savepoint, and answers each caller
    once that transaction has committed. A write that fails rolls back alone. A wide build's units
    finish by the thousand, so their records share a few commits rather than each paying an fsync
    in turn behind the lock, and the lock is only ever contended between processes. The queue is
    bounded, and the committer ends with the database, after answering what's queued.
  - Reads run off the runtime's workers: an async caller's on Tokio's blocking pool, and a unit's
    own lookups in dataflow inside its decision's job on the data-parallel pool. No more run at
    once than the connections the database keeps open for them, and a read past them waits for one
    to come back, so a wide build's thousand lookups queue for a connection rather than each
    opening one.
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
| Build trace | JSON lines with a schema, `trace.schema.json` version 13.2, which reads 13.0, each minor additive | core | benchmarks, profiling tools |
| Cache manifest | JSON with a schema | core | core on other machines |
| Benchmark record | JSON lines with a schema, `record.schema.json` version 17.1, which reads 14.0 | benchmark harness | benchmark comparisons, the execution measurement, every backend's speed claims |
| Operation counts | JSON lines with a schema, `counts.schema.json` version 1.2, which reads 1.0 | benchmark harness | the bar's verdict, every report of a build's filesystem, mount and connection work |
| Cargo critical path | JSON lines with a schema, `cargo-path.schema.json` version 6.0 | benchmark harness | every report setting Shikumi's critical path beside Cargo's |
| Overhead fixture graph | JSON with a schema, `overhead-units.schema.json` version 4.0, which writes its version as `{"major", "minor"}` like every other contract | benchmark harness | the execution measurement |
| Cores record | JSON lines with a schema, `cores.schema.json` version 2.5 | benchmark harness | every breakdown of a gate's, a job's or a reading's CPU by step, and of its storage I/O by process |

A contract changes only through a reviewed design change, by a version bump its schema records. Ten
contracts are current: the five benchmark contracts, with their schemas in `bench/schema/`; the build
trace, owned by `shikumi-trace` with its schema in `crates/trace/schema/`; the registry document, the
serialized declarations and the toolchain context, with their schemas in `crates/registry/schema/`;
and the lock, with its schemas in `crates/lock/schema/`. A trace is a header line, then a line per run
of a step, timed on the monotonic clock from the trace's start, with what released it: the
command's start, the step whose data it needed, a time part way through another unit's step, as a
fused pair releases its metadata unit, or a resource it queued for and when it asked and got it.
A queue behind one of the build's own steps also names that step and when it held the resource,
`held-by`, as a write queued for the state database's write lock names the write that held it,
so a reading says whose hold the queue waited on, and the critical path counts the wait as that
step's work.
The header holds when the trace started on the Unix clock and on the machine's monotonic clock,
which puts the spans on the clock of whatever process timed the build. A span timed on the
build's runtime thread also gives that thread's time on a CPU and its run delay, the time it sat
runnable waiting for a CPU, read from its schedstat beside the span's start and end, and a queue
asked for or granted on that thread gives the same counters beside its ask and its grant; a span,
ask or grant read on another thread or in another process gives none. A step it names was written before it and ended by its start, which reading a trace checks. Then a
line per unit saying which executor ran it, and whether as one process with its pair, or that it
was reused, and, where its program said, when the tool it runs started and exited: the Rust
builder stamps rustc's start and exit on the clock the trace reads and prints them in a line the
backend names, which the engine keeps out of what the program printed. The same line holds each
part of the unit's setup and of its program's work around its tool, and each bounded resource the
unit held, with when it was granted and given back. Its unmounts part also says how many of its
slot's last entries it took down and the CPU its slot's process spent on them, which beside the
part's wall time tells work from waiting, on the kernel's mount lock among others. Then a lock
wait line for each time the build found a lock file's lock held by another holder: the lock's
path, when the taker found it held and when it held it, recorded by the hook the taker gives the
lock's one taking function, from inside the blocking job that waited. A lock taken at once has
none. Then a wake line
for each time the build's runtime thread parked and came back, and for each input the gatherer took,
which arm of its wait took it. The runtime's park and unpark hooks record the thread's, and whether
it blocked: Linux counts the thread's voluntary switches, and one counted since the park means the
thread waited, while none means the runtime's driver had an event ready at once; a kernel that keeps
no such count leaves it unmeasured. Each unpark also says what woke the thread. The build's root
future and each task the engine's scheduler spawns are wrapped so their wakers mark, as they fire, where the
wake came from: another thread, the blocking pool, the data-parallel pool, or Tokio's driver on the
runtime thread itself, which covers I/O, signals and timers without saying which, since Tokio's
stable API doesn't. The first mark since the last unpark is the one written, and a mark from a job of
either pool also names the file and line of the call that started the job. With none, the unpark
hook names a task no wrapper watches that another thread woke, which waits in the runtime's global
queue, or calls the wake unseen. So a reading puts each wait of the runtime thread on what ended
it, with no profiler beside the build. A build ends it
with a line saying the source and output bytes it sent and, when it keeps incremental sessions, how
many work products those took from the sessions they were seeded with, since a session is kept
after its unit's line, and every store path it added: the engine records each where it adds it or
has it built, and the paths its roots' links gained, so a measurement can delete what each of its
jobs made. The same line names the outputs it handed Shikumi's cache and how it placed its
executables, and an owner's what it copied to the cache's disk tier. Its steps are the same closed set a benchmark record's buckets name, so a
measurement and a trace of the same build agree.

The state database isn't a contract: no other program reads it. It's the core's internal state, with
a versioned schema and migrations so a newer Shikumi opens an older database.

### The benchmark harness

The benchmark harness is a maintained component, the `shikumi-bench` crate in `bench/`, and it's
current. It owns the fixture generators, the native-tool baselines and the three benchmark contracts
above. After its timed rounds a bar runs counted rounds, in which every build of both candidates
runs under `shikumi_sandbox::count`: a seccomp filter on the build's thread hands each sync,
create, unlink, rename, mkdir, rmdir, mount, unmount and connect its process tree makes to a
listener, which counts it by the program that made it and lets it go on. Counting slows every call
it counts, so a counted round gives counts and no timings, and the verdict sets each row's counts
beside Cargo's, per crate the scenario builds.

A measurement measures one checkout: the bench builds that checkout's own flake outputs, fetched as
Git tracks the checkout, its `shikumi` package, built with the release profile, and its
`rust-toolchain`, the builder every Rust unit runs among it. A `--shikumi` or `--toolchain` that
isn't one of those store paths is refused, naming both, so no row measures a binary or a builder
the checkout doesn't make. Every record and count of the run names them, with the digest of the
checkout's diff from its commit, in a field earlier records omit, which is why it's additive. A
diagnostic run can place Shikumi's own directories elsewhere, one typed set of them the option,
the records and the verdict all read; its records name the placement in another additive field,
and the verdict never judges its rows. The verdict judges a row on its pairs, Shikumi's wall minus
Cargo's in each round the two built one after the other, so load that slows a round moves both
halves together; one definition of the pairs, read by the verdict and its table. Every speed
claim in Shikumi is measured through it.

A late step is broken down by the same harness, from what a job kept: `bar late` takes every
step past the trace's late bound, marks those its wait for a CPU keeps from being late, and cuts
each one's stretch at every record's edge. Each piece goes to the
one part its record gives it: the trace's park and unpark lines, and when the job kept a perf
capture, the runtime thread's switch records and its own stacks. A park is named by the wake that
ended it and, for a pool's job, the file and line that started the job, so parts group by both; a
piece a lock wait line covers names that lock's path. A piece no record covers is the remainder,
kept apart from every part, so a breakdown never sums by construction; a park a blocking-pool
job's wake ended that names no site, under no lock wait and with no kernel chain, is a remainder
of its own beside it, since the parts give it a kind and nothing else. A piece no record was there
for is not observed, naming which. The runtime thread is the one a per-thread
capture followed inside the build's trace, else the `shikumi` main thread the system-wide capture
saw most there. With a wakeup capture, a stretch off its CPU is named by the wakeup that ended it,
its waker's task and kernel path, and from the wakeup to the switch-in is the thread's runnable
part. `bar late` also sets each critical-path wait for admission beside the build slots held over
it, on the path `shikumi_trace::path` walks, the same one the critical path's breakdown reads.
Each step's lateness is also split by the runtime thread's counters where it began, its release's
end or the grant after it, and where it ended, its own start or its ask: on its CPU, waiting for a CPU, parked as the rest, and as remainder any growth past the
lateness. A trace that records none, or a stretch without readings at both ends, says why.

`bar structure` reads the same kept traces for what [Shikumi's cache](#shikumis-cache) promises a
build: no unit output's bytes sent to the store, no output any build of the job handed the cache,
the untimed builds a row ran before its timed one included, among the store paths a build or its
owner added, held or rooted, which their build lines name, and no executable placed by copy where
the memory root's filesystem runs programs, which a build line's `installed` says. `bar units` reads the same kept
traces for their units' tool time. The trace names no unit kind,
only how a unit ran, so that's what it sums by: the executor and, in the owned sandbox, whether the
unit's process was its pair's and whether it started from a session. Both readers find a record's
kept trace through one function in the bench's trace reader.

A system-wide capture of a measured job runs to tens of gigabytes, and `perf script` decodes all of
it on one thread whatever it's asked for. So the bench reads perf.data itself. The traces are read
first, since their late steps give the windows the capture is needed in. The data section is cut
where perf ended a round of flushing its buffers, each cut checked by walking the records after it,
and the pieces are walked side by side on the data-parallel pool. Only samples inside a window are
decoded, and a thread's stretch is never drawn across the unread time between two windows.
A capture on any clock but the monotonic one is refused, since the traces' times are monotonic and
another clock's would place every sample wrong. A lost or compressed record isn't read past
silently: the bench refuses compressed records, and places each ring-buffer loss after the last
sample on its CPU. No stretch is drawn over a loss, so the time it covers is the remainder.

A switch record names only the task leaving its CPU. So a thread's state at a moment is in the
capture only as far as its next switch-out, whose CPU's sample before it says when the thread came
on, and that switch-out can lie any distance past a window. The first walk indexes each round by
the span of times its samples carry. Wherever a late step's start or end isn't covered by one of
its thread's stretches, the read widens around that step, twice as far each time, walking only the
rounds whose times reach the new stretch, until the step is covered or its build is read to its
ends. The per-thread stack captures, which need perf's unwinding, go through `perf script` on the
same pool alongside, and so do the per-thread cpu-clock captures. A switch-out's stack says only
where a running stretch ended, so where cpu-clock samples of the thread are given, they name what
the stretch ran.

`bar thread` reads one per-thread capture whole, for a thread no trace names, such as the bench's
own. A capture recorded with `--switch-events` keeps both ends of every stretch, so its records
alone give the window, and `perf script` prints them in time order on one pass, which is enough at
the size of one process's capture. What it can't show is a record perf skipped, so the reading
counts the file's switch records on the pool beside the decode and refuses a capture whose two
counts differ.

The bench names every released trace version, so a record can say which one it read, and reads
the ones whose lines its types can take as that version meant them. That set is 13.0 to 13.2:
every older trace names the build's room for outputs, its adds and its adder, which 13.0's steps,
resources and wake sources can't read as anything, so an older campaign's traces are read by the
bench of the commit that measured them. The trace crate's own reader takes its own major's
minors, 13.0 to 13.2.
The bench's records are another matter, since the regression rule compares each row with the last
campaign's: it reads every record version it can map, 14.0 to 17.1, which share one shape, and each
record it reads keeps the version it was written at. A record before 17.0 can name the steps and
the resource 13.0 dropped, `output-wait`, `eviction` and `output-room`; the bench reads them as
they were written and refuses them in a 17.0 record or later. A record before 17.1 has no rows in
copies of their own and says nothing of the machine around each build. What else differs between
the versions is
what a critical path's waits mean, so a verdict over an older record says which version it read
and what that version charged a wait to. The bench changes a candidate's own files only by
running that candidate. It reads a candidate's state database from a copy made by SQLite's online
backup, the source opened read-only, since opening a database brings its schema up to the
opener's version and an older candidate would then refuse its own state.

A job ends with the machine as it found it, however it went. As it starts each worktree and build,
it notes them, along with what it has gathered of their adds. A job that fails waits for each
worktree's owner, since an owner still at work would add after its trace was read. It then takes
every path its traces name, removes its tree and what its builds put in the memory root, deletes
those paths, and fails with its own error beside any the clean ran into. A round that failed on
what a build did, a record the checks refused or an edit the file's bytes don't show, keeps its
tree beside where it was instead, as evidence. Its lead builds' traces stay in it, and a copy of
each candidate's state database is made into it. Its roots are released first, so it holds no
store path and the deletes still take every path its builds added. The error says where it's
kept. A back-to-back row checks each edit by the file's bytes after it, and checks the timed
build's file again as that build starts. [The capability page](../reference/capabilities.md#benchmark-fixtures)
says what it provides today.

## Scale

Shikumi is designed for repositories of 100k source files, a few thousand crates and many teams.

- **Edit loop:** O(affected units) `.drv` writes and builds, plus one batched validity query. The
  evaluator isn't in it. Each unit the edit reaches costs an index lookup and, when its output can
  be reused, one more round trip on the build's hold.
- **No-op build:** a stat per input of the plan cache's key and a read and parse of its entry,
  which grows with the units; a stat of each file of every path package's source; one read of the
  action index per group of the walk; then the no-op guards, a stat per output and kept snapshot,
  a few links and the newest generation's snapshot list, with no connection to the daemon, or,
  when one fails, one batched validity query over the sources, what the walk found and the
  generations' manifests and snapshots.
  Synthesizing every unit's derivation for the lookup, and writing every node's file and path,
  grows with each unit's direct dependencies, since a unit names only its direct libraries and
  their [reach nodes](#rust-reach-nodes), so a no-op grows with the crates, not with crates times
  what each reaches. It's spread across the data-parallel pool as each unit's inputs are found,
  and every pass over all the units, taking what the walk found and holding it to the newest
  generation, runs there too. Target 300 ms or less.
- **Shell entry on a cache hit:** a stat per keyed Nix file, rehashing only changed ones, and a read of
  the kept document. Target 0.2 s or less. Producing the registry document on a hit measures 89 ms
  at 3000 projects and 6002 tracked `.nix` files and 281 ms at 10000 projects and 20002 files, on 16
  cores: it grows with the document, which a shell needs only part of.
- **Closures:** a build keeps each path's references once, so its table is linear in the paths
  and references its units read. A unit's closure is the union of its inputs' kept closures, each made once
  and costing four bytes a path, summed over the distinct paths units read. The
  engine compares it in order with the closure its build slot's last run had, a comparison per
  path, and hands the slot only the difference, which the slot works out and mounts and unmounts
  alone, so the slot's work and the kernel's serialized mount work follow what changed between a
  slot's runs rather than a unit's reach. Clearing the slot's view reads each name in it, a lookup
  by name each, in memory. After a run its process looks up each entry the run bound, and the
  ones it kept only when it heard a change to one. It holds an inotify watch for the view and each
  directory above it, a handful per slot whatever the reach, against the user's
  `fs.inotify.max_user_watches`, and each slot holds one instance against
  `fs.inotify.max_user_instances`.
- **Views:** a view holds an inode and a dentry per entry, its mountpoint, about a kilobyte of
  kernel memory each, so a slot whose unit reaches 3,000 crates' outputs holds a few megabytes for
  them, and the machine's full set of slots a few tens; what programs write there beside their
  outputs is bounded at 64 MiB a view. Setting a view up is one tmpfs mount per slot process; each
  run then costs a bind per entry added, an unmount and a rename per entry removed, all in memory,
  and a bind and an unmount for its output, under the kernel's mount lock as every bind is.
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
| A cache row never names a copy that isn't there, and a copy a reader leased is never released from under it | [Shikumi's cache](#shikumis-cache) | the engine's cache tests, which stop a landing at each of its steps, race two builds on one output, change a copy between builds and during a landing, and land while a reader holds its lease; current |
| A worktree never has two supervisors or a lost service | [service supervisor](#service-supervisor) | the four lifetime tests |
| Every Nix implementation serializes the same declarations and yields the same findings, for declarations that don't inspect the evaluator | [declaration layer](#the-declaration-layer) | the `registry-no-builds-*` gate checks, which hold each implementation's serialized declarations for every fixture, and its classified evaluation failures, to one tracked reference, and the registry crate's tests, which hold the document and the rendered findings those declarations give; current |
| A project's declaration comes out the same evaluated beside others as evaluated alone | [declaration layer](#the-declaration-layer) | the `registry-no-builds-*` gate checks, which compare every project of a failing fixture on one core with the same project focused on, and the producer's tests over every mix of failures; current |
| No builds during evaluation, no import-from-derivation | [declaration layer](#the-declaration-layer), evaluating through [the context cache](#context-cache) | the `registry-no-builds-*` gate checks, one per implementation, which plant output reads in a declaration and in the catalog, a `builtins.exec`, and the toolchain context's `outPath`, that the producer has to refuse, or for the context compute without building, with a control that reaches each; current |
| An evaluation reads only the keyed files and the locked nixpkgs | [the context cache](#context-cache) | the `registry-no-builds-*` gate checks, which plant a store path with its context stripped, an untracked file, `.git`, a file outside the repository, a symlinked directory, an absolute symlink, a file that isn't `.nix`, the clock, the host's system and a search-path lookup, each refused with a control that reaches it; current, with the limits under the context cache |
| The registry document holds no store paths and is identical across worktrees of one commit | [declaration layer](#the-declaration-layer) | the checker refusing a store reference or the repository's location, and taking the hash out of every store path a finding quotes, and the `registry-worktrees` gate check, which compares two worktrees with different untracked files and plants the location's name and a listing of the repository, which have to give the two the same findings while a control evaluating each checkout itself tells them apart; current, with the limits under the context cache |
| A cache hit is what a miss would give | [the context cache](#context-cache) | the registry crate's tests, which change each part of the key alone and have to miss; current |

The owned sandbox's escape tests read undeclared files and store paths from inside it, and attack
its mounts, descriptors, network and process tree.
