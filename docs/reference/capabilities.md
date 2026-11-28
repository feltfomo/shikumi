# Shikumi capabilities

Shikumi is a build system and project registry for multi-language repositories, with the Nix store as
its cache. A repository declares its projects once, and Shikumi derives their builds, dev shells,
verbs, hooks, services and formatting from those declarations. Each language's compiler pipeline is
cut where an output can be cached on its own, so an edit rebuilds only the units it changed.

| Area                                                          | What a repository gets                                    | Status          |
| ------------------------------------------------------------- | --------------------------------------------------------- | --------------- |
| [Where it runs](#where-it-runs)                               | CppNix, Determinate Nix and Lix, on Linux (WSL 2 included) and macOS on Apple silicon | Accepted target |
| [Declarations](#declarations)                                 | projects that declare themselves, checked in one pass     | Current         |
| [Registry document](#registry-document)                       | one versioned JSON view of every project                  | Current         |
| [Packages and toolchains](#packages-overrides-and-toolchains) | one catalog, one owner per setting                        | Current         |
| [Lock](#lock)                                                 | one lock for toolchains and third-party artifacts         | Current for toolchains; third-party artifacts are a target |
| [Build graph](#build-graph)                                   | per-stage caching in the store, early cutoff, queries     | Accepted target |
| [Execution mechanism](#execution-mechanism)                   | how each unit actually runs                               | Accepted target |
| [Languages](#languages)                                       | C, Rust per crate, Kotlin and Java, Python and Nushell    | Accepted target |
| [Rust below the crate](#rust-below-the-crate)                 | caching finer than one crate                              | Accepted target |
| [IDE project models](#ide-project-models)                     | the model each IDE needs, from the build                  | Accepted target |
| [Steps and verbs](#steps-verbs-and-tasks)                     | derived tasks, cached steps and tests                     | Accepted target |
| [Shells](#shells)                                             | focused and global shells for bash, zsh and fish          | Accepted target; environment declarations current |
| [Services](#services)                                         | per-worktree services under Shikumi's own supervisor      | Accepted target |
| [Hooks](#hooks)                                               | per-project format and lint hooks, per worktree           | Accepted target |
| [Formatting](#formatting)                                     | one formatter per file, cache shared across worktrees     | Accepted target |
| [Formatting mechanism](#formatting-mechanism)                 | treefmt wrapped, or Shikumi's own                         | Open            |
| [Rust tests](#testing-shikumi-itself)                         | Shikumi's own Rust tested under nextest                   | Current         |
| [Store conformance](#store-conformance)                       | paths, transports and cutoff checked against all three    | Current         |
| [Nix tests](#testing-shikumi-itself)                          | nix-unit tests of the Nix side                            | Current         |
| [Benchmark fixtures](#benchmark-fixtures)                     | seeded fixtures, the Cargo baseline, the result record    | Current         |
| [Out of scope](#out-of-scope)                                 | what Shikumi deliberately doesn't do                      | Out of scope    |

## Where it runs

| Target                     | Role                                                    | Status          |
| -------------------------- | ------------------------------------------------------- | --------------- |
| CppNix and Determinate Nix | primary                                                 | Accepted target |
| Lix                        | supported; all three implementations have to work       | Accepted target |
| Linux, any distribution    | target platform                                         | Accepted target |
| macOS on Apple silicon     | target platform, unverified until a test machine exists | Accepted target |
| macOS on Intel             | not a platform                                          | Out of scope    |
| Native Windows             | not a platform; Windows runs Shikumi in WSL 2           | Out of scope    |

Shikumi uses only what the three Nix implementations share, runs as an untrusted daemon user and
never changes the host's Nix. Intel macOS is out because the pinned nixpkgs doesn't build for it,
and Shikumi's Nix side depends on that nixpkgs alone.

Windows users run Shikumi inside WSL 2, which is a real Linux kernel, so Nix and Shikumi run there as
on any Linux. WSL 2 isn't tested on its own, but what Shikumi relies on there, the kernel's
namespaces, the Nix daemon and the store, is what the Linux tests cover. Two things matter: keep the
repository in WSL's own filesystem, never under `/mnt/c`, whose file access is too slow for a build
system, and enable systemd in WSL, which Nix's multi-user daemon needs.

## Declarations

| Capability                                                        | Status          |
| ----------------------------------------------------------------- | --------------- |
| One manifest, one declaration file per project                    | Current         |
| Plain records through the `shikumi.project` factory               | Current         |
| Schema with required fields, closed enumerations, typed paths and globs | Current  |
| Checking in one pass, each finding with a code, path and source position | Current |
| Findings rendered against the user's file, or as JSON             | Current         |
| Evaluation failures as findings at the user's code, by kind       | Current         |
| Each project evaluated on its own, so one failure leaves the rest checked | Current |
| A failure only inside Shikumi's own Nix reported as a Shikumi bug | Current         |
| Extension namespace with the repository's own schema              | Current         |
| Module adapter for NixOS and Home Manager                         | Current         |
| Module adapter for flake-parts                                    | Current; unverified against flake-parts itself |
| Global and focused compositions                                   | Current         |
| The remainder as a scope                                          | Current         |
| The remainder's own format, lint and checks                       | Accepted target |
| Refusal at build, shell, verb, hook, service and query            | Accepted target |
| Typed parameters, sensitive inputs, confirmation, timeout, locks  | Accepted target |
| A generated command CLI with listing, planning and completions    | Accepted target |

A repository lists its projects in one manifest, `shikumi.nix` at its root, and each project has one
declaration, `project.nix`, in its directory. Nothing is discovered by scanning, so joining is a
reviewed change to the manifest. A declaration file returns `shikumi.project` applied to a plain
record, and it's called with whichever of `shikumi` and nixpkgs' `lib` it names.

```nix
# shikumi.nix
{ types }:
{
  projects = {
    core = "libs/core";
    web = "apps/web";
  };
  extensions.team = types.record { owner = types.required types.identifier; };
}
```

```nix
# apps/web/project.nix
{ shikumi, lib }:
let
  services = import ./services.nix;
in
shikumi.project (
  {
    project = {
      summary = "The web front end";
      maintainers = [ "web-team" ];
      dependsOn = [ "core" ];
    };
    steps.bundle = {
      description = "Bundle the site";
      exec = "bundle --release";
    };
    # the local server talks to the development database, so it's declared only beside it.
    commands = lib.optionalAttrs (services.services ? database) {
      serve = {
        description = "Serve the site locally";
        exec = "serve --port 8080";
      };
    };
    extensions.team.owner = "web";
  }
  // services
)
```

- **Declarations are plain records**: a flat set of small records, `project`, `packages`, `env`,
  `toolchains`, `steps`, `commands`, `services` and `extensions`, with a step's `after` as the one
  ordering edge. What a project writes
  is what Shikumi reads, with no merge order and no priorities. A large declaration splits across
  files with plain `import` and `//`, and a condition is `lib.optionalAttrs` or a list of entries.
  Composition across projects is the manifest.
- **Schema.** [The declarations reference](declarations.md) lists every field, type and finding code,
  generated from the vocabulary the checker checks with. A required field with no value is a
  finding, never an empty default, enumerations are closed, and paths and globs can't leave the
  repository. Text the document carries can't refer to a store path or contain the repository's
  location.
- **Checking in one pass.** Shikumi's checker, in Rust, checks every composed project at once against
  the declaration record and the repository's extension schemas, then across projects: a dependency
  names a listed project, a step runs after a step of its own project, neither dependencies nor steps
  loop, a command, service or toolchain name has one owner, every toolchain import names a toolchain
  its project defines, every package picked is in the catalog, no shell gets one variable twice or
  two packages under one name, every listed directory has a declaration, and no listed directory
  lies inside another.
  It returns every finding, each with a stable code, the field's path and its source position.
- **Source positions.** Every attribute keeps the file, line and column that defined it, through
  `import` and `//` too, relative to the repository root. A list element has no position of its own,
  and neither has an attribute that `builtins.mapAttrs` built or one whose position lies outside the
  repository, such as one nixpkgs' `genAttrs` built. Each of those is located at the nearest
  enclosing field that has one.
- **Readable findings.** `shikumi registry check` renders the findings against the user's own files,
  the way rustc does, or prints the document that carries them with `--format json`. Shikumi's Nix
  never throws on a declaration that Nix can still represent: a value of the wrong kind, such as a
  function or a path where text belongs, comes back as a finding.

```text
error[unknown-reference]: `project.dependsOn[1]` names `nowhere`, which isn't a listed project
 --> projects/dangling/project.nix:6:5
  |
6 |     dependsOn = [
  |     ^^^^^^^^^
  = help: list `nowhere` in the manifest, or take it out of `dependsOn`
```

- **Diagnostics as data.** The registry document carries the findings. One that carries any has no
  projects, and every consumer refuses it, naming every finding: the producer and the viewer share
  one refusal, and the table's refusal row lists the entry points that are targets.
- **Extension namespace.** A repository declares a schema per namespace in its manifest, written in
  `shikumi.lib.types`, and projects put metadata under `extensions.<namespace>`. Shikumi checks it
  against that schema and passes it to the document unchanged. A namespace without a schema is
  refused, and so is a schema built from anything but the public vocabulary.
- **The module adapter.** `shikumi.lib.modules` has a module each for NixOS, Home Manager and
  flake-parts whose `shikumi.projects.<name>` option takes a `shikumi.project` result and gives back
  the same value, with no merging and no schema of its own. flake-parts gets the option at the top
  level and per system. The NixOS and Home Manager modules are tested in those module systems. The
  flake-parts module is tested against a copy of flake-parts' own option declarations, not
  flake-parts itself, so it's unverified there.
- **Compositions.** The global composition holds every project plus the remainder. A focused
  composition holds one project, every project it depends on and every project whose toolchain it
  imports, transitively, and never reads any other declaration. Both read the whole catalog.
- **The remainder** is the scope of every source outside the listed directories.
- **Evaluation failures.** A declaration that Nix can't evaluate, because it doesn't parse, uses a
  variable nothing defines, calls something that isn't a function, throws, fails an assertion or
  holds text that isn't valid UTF-8, comes back as that project's finding. The finding names the
  kind, sits at the innermost place in the user's own files the evaluator's trace passed through,
  or at the project's file where the evaluator gives none, and lists the user's other places on
  the way as notes. Shikumi's own frames and nixpkgs' are
  left out. Text that isn't valid UTF-8 is located to its field. A failure Shikumi doesn't recognize
  keeps the evaluator's own message, and one whose frames lie only in Shikumi's Nix is reported as a
  bug in Shikumi, with those frames for the report. Each project is evaluated on its own terms, so
  every other project is still checked in the same run, its findings beside the failure, and a
  focused composition gives each of its projects what the global one gives. A manifest
  that fails to evaluate is the one finding, since every project's directory is its to say. The
  kind, the location and the user's frames are the same on CppNix, Determinate Nix and Lix; the
  evaluator's own wording isn't.

```text
error[thrown]: evaluation threw an error: summary is required
 --> projects/thrown/helpers.nix:2:49
  |
2 |   required = name: value: if value == null then throw "${name} is required" else value;
  |                                                 ^^^^^
note: reached from here
 --> projects/thrown/project.nix:7:15
```

People author declarations in Nix, and the real Nix evaluator runs them. `shikumi.lib` takes the
nixpkgs source tree from whoever imports it, runs on its `lib` and reads its package set for the
catalog, and the `shikumi` command evaluates with the nixpkgs the repository's [lock](#lock) pins.

Every evaluation runs in pure mode from a store copy of exactly the files it may read: the manifest,
and the `.nix` files Git tracks inside a listed project's directory or the catalog's. A declaration
that imports or reads anything else is refused, naming the file:

```text
error[not-keyed]: `app/untracked.nix` is read here, and evaluation may read only the repository's keyed files
 --> app/project.nix:5:15
  |
5 |     summary = import ./untracked.nix;
  |               ^^^^^^
  = help: keep what a declaration reads in a `.nix` file Git tracks, inside a listed project's or the catalog's directory, and not behind a symlink
```

A read that would tie the declarations to the machine or the moment, of a file outside the
repository, the clock, the host's system, a search-path lookup such as `<nixpkgs>` or a URL, is an
`impure` finding. What the evaluation came to is cached, so producing the document again reads
nothing but the stat of each of those files; [the context cache](../explanation/architecture.md#context-cache)
says how.

## Registry document

| Capability                                                    | Status          |
| ------------------------------------------------------------- | --------------- |
| `shikumi.registry` version 1.0, with a published schema       | Current         |
| No store paths, no command lines, identical across worktrees  | Current         |
| No builds or reads of build outputs while producing it        | Current         |
| No state written into the checkout                            | Current         |
| A read-only viewer                                            | Current         |
| Available as a store path to every step, command and service  | Accepted target |

- **The document** is JSON with a published schema,
  [`registry.schema.json`](../../crates/registry/schema/registry.schema.json), and a major and minor
  version. A reader takes only the version it was built for, and refuses an unknown field. The
  serialized declarations the checker reads, failures included, are a contract of their own, with
  the schema [`declarations.schema.json`](../../crates/registry/schema/declarations.schema.json),
  and so is each evaluation's answer, with
  [`evaluation.schema.json`](../../crates/registry/schema/evaluation.schema.json).
- **What it holds.** Each project's directory, summary, maintainers, dependencies, toolchain imports
  with the project each comes from, packages, environment variables, the toolchains it owns, steps,
  commands, services and extension metadata; the catalog's systems, its package names and each
  override's reason and release; the composition's focus, the remainder, and the diagnostics. A
  step's or command's command line and an override's build are declared and never copied in, and
  neither is a package: the document names packages by their catalog name and holds no store path.
- **Identical across worktrees.** Two worktrees of one commit, at any paths, with any untracked files, produce the same bytes,
  on every supported Nix, and every implementation serializes the same declarations and yields the
  same findings for a declaration that doesn't inspect the evaluator. One that asks which evaluator
  it runs on, through `builtins.nixVersion` or a test for a builtin, gets that evaluator's answer, as
  Nix gives it. A string that carries the repository's location or a store path is refused, source
  positions are relative to the repository root, and the evaluation sees no environment variables.
- **No builds.** A declaration that imports, reads, hashes or tests for a build output is refused,
  naming the derivation, whether or not it took the path's string context off, and so is one that
  runs a program through `builtins.exec`, whatever the caller's Nix configuration says.
- **Nothing outside the keyed files.** A declaration can't read a file Git doesn't track, `.git`, a
  file outside the repository, a file behind a symlink, a file that isn't `.nix`, the clock, the
  host's system or the search path. A directory listing of the repository reads the store copy,
  which is the same from every worktree of a commit, and text that holds the copy's location or its
  name is refused as the repository's location. A finding that quotes a store path, from an
  evaluator's error or a package's name, quotes it without its hash.
- **Only what it entered.** Each evaluation opens Shikumi's store under a database of its own that
  registers only its keyed copy, the layer and the locked nixpkgs, so naming another repository's
  copy, or an earlier one of its own, by its NAR hash or its path is an `impure` finding however
  full the store is, and a cached run and a fresh one agree. Every file a declaration's evaluation
  reaches, nixpkgs included and however it's reached, by `import`, `scopedImport`, the module system
  or `callPackage`, is evaluated without any builtin that reaches a fetcher: `getFlake`,
  `fetchTree`, `fetchGit`, `fetchTarball`, `fetchurl`, `fetchMercurial` and `fetchClosure`. On
  Determinate Nix, `getFlake`, and `findFile` with a `flake:` lookup-path entry, read any flake,
  commit or directory on the machine in pure and restricted mode. A lookup-path entry that names a
  scheme, given to `findFile` or bound as `__nixPath` for `<...>`, is refused the same way; the
  lookups nixpkgs makes itself, such as `<nix/fetchurl.nix>`, still resolve. Reaching any of them
  is an `impure` finding.
- **Lix and the copy's location.** Lix reads Shikumi's store at its real location, so a
  declaration's `./.` and its source positions are where the copy lies under this machine's cache
  directory, where CppNix and Determinate Nix give the store path (lix `libexpr/eval.cc`,
  `EvalPaths::toRealPath`). Text holding that location is refused everywhere; on Lix, every
  evaluation that misses the cache also runs again against a second copy of the store at another
  location, and a declaration whose answer differs between the two, because it built a value from
  where the copy lies, such as its length or a hash of it, is a `location` finding. CppNix and
  Determinate Nix evaluate once, and such a value is the same on every machine there, since the
  store path depends only on the copy's content.
- **Limit: a prefix of the cache directory on Lix.** A value built only from a prefix both copies'
  locations share, part of the cache directory's own path, is the same under both and isn't
  refused, so on Lix it can differ between users. Lix upstream owns what's missing: a way to
  evaluate a `local?root=` store at its logical store path, as CppNix and Determinate Nix do. The
  closing item is a request to Lix for that. Until then Shikumi refuses every location value that
  differs between the two copies, and passes one built from their shared prefix. This reopens when
  the request lands or is declined.
- **No state in the checkout.** Producing it writes nothing there.
- **The viewer** prints the project list, one project's detail, the document, its findings, the
  declarations as Shikumi read them, the toolchain context, the schemas and the declarations
  reference, run from the repository root or given `--root`. It refuses a document with a diagnostic the same way every
  consumer does, rendering each finding against the repository's files.

```fish
shikumi registry list
shikumi registry show web
shikumi registry document --focus web
shikumi registry check --format json
shikumi registry declarations
shikumi registry schema declarations
```

## Packages, overrides and toolchains

| Capability                                                                      | Status          |
| ------------------------------------------------------------------------------- | --------------- |
| One catalog naming every package a shell or step may use, picked by name        | Current         |
| A package outside the catalog refused                                           | Current         |
| Two packages under one name on one path, propagated inputs included, refused    | Current         |
| One overlay on the pinned nixpkgs, each entry with its reason and its release   | Current         |
| The catalog read for every system the manifest names                            | Current         |
| The pinned nixpkgs held in Shikumi's own lock                                   | Current         |
| One owning project per toolchain setting, imported by name                      | Current         |
| The catalog's packages resolved to store paths for the toolchain context        | Current         |
| Repository tools built as derivations, so entering a shell never compiles a tool | Accepted target |

A repository names its catalog in the manifest: a directory holding `catalog.nix`, and the systems
its package set is read for. The catalog is called with nixpkgs' `lib` and names each package by its
attribute path in the pinned nixpkgs, such as `jdk21` or `nodePackages.prettier`. Shikumi resolves
each path in every system's package set, with the catalog's own overlay applied.

```nix
# shikumi.nix
{
  projects = {
    core = "libs/core";
    web = "apps/web";
  };
  catalog = {
    directory = "catalog";
    systems = [
      "x86_64-linux"
      "aarch64-darwin"
    ];
  };
}
```

```nix
# catalog/catalog.nix
_: {
  packages = {
    jdk = "jdk21";
    kotlin = "kotlin";
    nodejs = "nodejs";
  };
  overrides.kotlin = {
    reason = "Kotlin runs on the JDK every JVM project builds with";
    release = "nixpkgs' own choice of JDK for Kotlin is the repository's";
    package = final: prev: prev.kotlin.override { jre = final.jdk21; };
  };
}
```

```nix
# libs/core/project.nix: owns the JDK toolchain
toolchains.jdk = {
  description = "The JDK every JVM project builds and runs with";
  packages = [ "jdk" ];
  env.JAVA_HOME.package = "jdk";
};

# apps/web/project.nix: uses it, and picks packages of its own
project.imports.jdk = "core";
packages = [ "kotlin" "nodejs" ];
env.NODE_ENV = "development";
```

- **Catalog.** Every package a shell or step may use is named once, under the catalog's `packages`,
  and projects and toolchains pick packages by that name, for their path or for a variable that
  points into one. A name the catalog doesn't hold is refused, and so is any pick in a repository
  without a catalog. The catalog is read once for each system the manifest names, each against that
  system's own package set, since a package can differ between them: nixpkgs' JDK on Apple silicon
  is a different build from Linux's. An entry whose path names no package on one of them, or a
  package that throws as it's read, as an alias nixpkgs has removed does, is refused at the entry,
  naming the system. A system nixpkgs doesn't know is refused at the manifest. A command line that
  names a store path is refused too, since it would run a package the catalog doesn't hold: a
  command runs what its shell's packages put on the path. A catalog that fails
  to evaluate is its own finding, and nothing is checked against it, so it doesn't turn into every
  project's finding.
- **Conflicts.** A shell's path holds the packages its sources pick, and everything those packages
  propagate. The global composition's shell holds every project and every toolchain; a focused
  one holds its project, the toolchains that project defines and those it imports. Two different
  packages on one path under one name are refused, naming both packages, both catalog entries, the
  propagated input that brought one of them there, the system, and both files that put them there.
  Two packages are different when their `name`, the `pname` and version nixpkgs writes, differs.
  They're under one name when one's `pname` or `meta.mainProgram`, the program it runs as, is the
  other's `pname` or `meta.mainProgram`. A clash between a project and a toolchain it uses is
  reported at the project, and a clash between two of either at the later one in name order. That's the check that catches a JDK 21 against a JDK 25, whichever of them
  arrives through another package's propagated inputs. Every propagation attribute is followed,
  `propagatedBuildInputs`, `propagatedNativeBuildInputs`, the four `deps*Propagated` and
  `propagatedUserEnvPkgs`, so a conflict is found however the shell takes its packages.
- **What the conflict rule can't see.** It reads what evaluation shows of a package, never what the
  package installs, since nothing may be built while declarations are read. So it misses two
  packages that put the same program on the path when neither names it as its `mainProgram` and
  their `pname`s differ, such as a `symlinkJoin` of a JDK under a name of its own; two builds that
  share one `name`, such as an override that keeps the version, where only the first one reached is
  followed; and a package whose build writes extra entries into its `nix-support/propagated-*`
  files beyond its attributes.
- **Overrides.** The catalog's `overrides` is the one overlay on the pinned nixpkgs, an entry per
  attribute it replaces or adds, each with `package = final: prev: …`, as in an overlay, `reason`,
  why it exists, and `release`, what lets it go. An entry missing either text is refused. The catalog
  never sees a package set, so a package that differs from nixpkgs' can only come from an entry: a
  catalog entry is an attribute path, with no `pkgs.extend` or `.override` to reach for. An overlay
  declared anywhere else is refused as a second overlay: an `overlays` field in the catalog, or
  `overrides` in a project's declaration.
- **The pinned nixpkgs** is the one the repository's [lock](#lock) pins. Moving it is
  `shikumi lock pin nixpkgs <tarball URL>`, which fetches the tarball and writes its hash.
- **Single-owner toolchain settings.** A setting such as the JDK or the Rust toolchain is defined
  under one project's `toolchains`, with a description, the packages it puts on the path and the
  variables it sets. Another project uses it through `project.imports`, naming the toolchain and the
  project that defines it, so a focused composition takes that project with it the way it takes a
  dependency. A second definition of one toolchain is refused naming both files, and so is an import
  of a toolchain its project doesn't define. A focused composition reads no declaration outside its
  closure, so it sees a second definition only there; the global composition sees every one.
- **Store paths.** Reading the catalog forces no package's `outPath` or `drvPath`, so it computes no
  store path unless an override's own code does. The document names each package by its catalog
  name and attribute path. The toolchain context resolves every catalog entry's package to its
  output's store path, for each system, without building it or reading anything a build writes, and
  isn't part of the document. A package nixpkgs refuses to evaluate, for its licence or a known
  vulnerability, has no path there. `shikumi registry context` prints it, as the
  [`toolchain-context.schema.json`](../../crates/registry/schema/toolchain-context.schema.json)
  record, version 1, which is unpublished while what its readers need is settled.
- **Repository tools** are built as derivations, so entering a shell never compiles a tool.

## Lock

| Capability                                                                | Status          |
| ------------------------------------------------------------------------- | --------------- |
| One lock per repository, Shikumi's own, at `shikumi.lock/`                | Current         |
| nixpkgs and nix-unit pinned by URL and NAR hash, fetched by hash          | Current         |
| JSON lines with a published schema, sorted, sharded by ecosystem and package | Current      |
| A missing or broken lock refused, naming the file and line                | Current         |
| Third-party artifacts, such as crates and Maven artifacts, in the same lock | Accepted target |
| Native lock data reused where it carries a usable hash                    | Accepted target |

```fish
shikumi lock pin nixpkgs https://github.com/NixOS/nixpkgs/archive/<revision>.tar.gz
git add shikumi.lock
```

```text
shikumi.lock/lock.json
shikumi.lock/toolchain/nixpkgs.jsonl
```

```json
{"ecosystem":"toolchain","name":"nixpkgs","url":"https://github.com/NixOS/nixpkgs/archive/<revision>.tar.gz","narHash":"sha256-…"}
```

- **One lock, sharded.** `lock.json` names the contract and its version, and every other file holds
  the entries of one package of one ecosystem, one JSON object per line, sorted. Two changes to
  different packages touch different files, so they merge without a conflict, and each line is one
  artifact grep finds. Each line has to be written exactly as Shikumi writes it. The schemas are
  [`lock.schema.json`](../../crates/lock/schema/lock.schema.json) for `lock.json` and
  [`lock-entry.schema.json`](../../crates/lock/schema/lock-entry.schema.json) for a line.
- **Toolchain sources.** nixpkgs and nix-unit are pinned as a tarball's URL and its unpacked tree's
  NAR hash, the hash a flake's lock writes as `narHash`, so the same tree pinned either way is the
  same store path. `shikumi lock pin` fetches the tarball with the host's `nix-prefetch-url` to hash
  it, or takes `--hash`. Producing the registry needs nixpkgs; Shikumi takes it from the host's
  store when that tree is there and fetches it by hash otherwise. Shikumi doesn't evaluate through
  flakes, which copy the whole source tree into the store on every evaluation miss.
- **Read as Git tracks it.** The lock is its tracked files, like everything else Shikumi reads, so a
  new shard is part of it once it's added to Git.
- **Third-party artifacts,** such as crates and Maven artifacts, are a target: content-addressed, one
  entry per artifact in shards of their ecosystem, each becoming a fixed-output derivation.
  `Cargo.lock` checksums are the sha256 of the `.crate` file, which an entry reuses. Where an
  ecosystem gives only sha1 or nothing, as Gradle does, Shikumi records sha256 and the URL itself.
- **One lock per repository.** No per-directory copies.

## Build graph

| Capability                                                 | Status          |
| ---------------------------------------------------------- | --------------- |
| Cut points per stage                                       | Accepted target |
| Early cutoff on all three implementations                  | Accepted target |
| Re-addressing, the mechanism early cutoff rests on         | Current         |
| Evaluation outside the per-edit loop                       | Accepted target |
| Third-party dependencies from the lock                     | Accepted target |
| Rust's registry crates from `Cargo.lock`, as fixed outputs | Current         |
| Escape hatches for generated code and build-time plugins   | Accepted target |
| Rust's build scripts and proc macros as units              | Current         |
| Non-redistributable marks, refused by the push path       | Current         |
| Affected query, dependency queries, "why did this rebuild" | Accepted target |
| Build traces                                               | Current         |
| An action index of the outputs units gave                  | Current         |
| Root generations per worktree                              | Current         |
| Eviction through a shared warm manifest                    | Current         |
| Pushing to a local binary cache                            | Current         |
| Remote cache and builders                                  | Accepted target |
| Provenance records and the push path's refusal             | Current         |
| Confirmation of asserted outputs by a sandboxed build      | Current         |

- **Cut points per stage.** Each language backend declares the stages of its pipeline where an output
  can be cached on its own, the unit of work at each stage, its declared inputs, and the
  reproducibility flags it needs. Stages stack.
- **Early cutoff.** A rebuilt unit whose output is byte-identical stops the rebuild there, on CppNix,
  Determinate Nix and Lix alike. Shikumi does this itself by re-adding outputs as content-addressed
  store paths, without content-addressed derivations.
- **Re-addressing** is current: given built outputs, Shikumi computes each one's content-addressed
  path from the NAR hash and references the daemon records, and sends bytes only for a path that
  isn't valid yet. An output that refers to its own store path is refused, naming the output. The
  conformance checks prove the cutoff end to end on every implementation. The engine re-addresses
  every unit a derivation builds, and a unit whose rebuilt output keeps its bytes stops the rebuild
  there: its dependents' actions are the ones already built.
- **Evaluation outside the per-edit loop.** A one-file edit costs work proportional to the units it
  touches, not to the size of the repository.
- **Third-party dependencies** are fixed-output derivations from the lock, fetched one by one. Rust's
  are current: each crates.io crate in `Cargo.lock` downloads by its checksum and is unpacked by a
  unit. A git dependency is read from the checkout Cargo made, as a path dependency is.
- **Escape hatches.** Code generation, Rust build scripts, proc macros, annotation processors and
  compiler plugins are declared steps with declared inputs and outputs. Rust's are current: a build
  script is compiled and run as two units, its directives reach the crates Cargo would pass them to,
  and a proc macro is a unit built for the host. A step that can't declare its
  inputs is marked impure, runs outside the cache, and is reported as such.
- **Non-redistributable outputs.** An output can be marked so it's never pushed to a public binary
  cache, such as a third-party jar whose licence forbids redistribution. The mark is current, recorded
  beside the output's provenance; the declarations that set it are targets.
- **Affected query.** Given a change, Shikumi reports every unit, test and verb it affects, and scopes
  a gate to them.
- **Queries.** Dependencies, reverse dependencies, and why a unit rebuilt.
- **Traces.** Every build can record where its time went: evaluation, `.drv` writing, store round
  trips, holds, sandbox setup, compiling and linking, per unit, and which executor ran each unit or
  that it was reused, and what let each step start: the steps whose data it needed, or the
  resource it queued for, and each resource a unit held and when. It also records each time the
  build's runtime thread parked and came back, whether it blocked and what woke it, and each
  input the build's gatherer took. Its build line names every store path the build added: the
  sources and derivations it sent, the outputs it published or had built, and its roots'
  generation, so whoever ran it can delete them once nothing needs them. It also names the
  outputs it handed Shikumi's cache. A build that fails still
  writes its trace, ending in a failed line that names what it added before it stopped, and a
  benchmark job deletes those as it deletes a finished build's. Traces are maintained
  product, not a debugging aid. The format is current:
  JSON lines with a published schema, `crates/trace/schema/trace.schema.json`, whose steps are the
  ones a benchmark record's buckets name.
- **Action index.** Each unit's derivation names the content-addressed output it gave, whichever
  executor ran it, so a build reuses an output without running anything once a hold says the store
  still has it. A no-op build whose plan came from its cache, whose outputs are the worktree's
  newest generation, rooted and on disk, asks the local daemon nothing: the connections every build
  starts opening at its start are dropped as it ends, without its waiting for them. Any other build
  asks the store one query before it runs a unit. A row whose output the store
  has lost goes at the warm manifest's next refresh. The index is local; the cache side is a
  target.
- **GC roots.** Each worktree's live outputs stay rooted through one manifest per build, kept as a
  bounded number of generations under the worktree's `.shikumi/roots/`. Concurrent writers in one
  worktree never lose or tear a generation. A worktree moved or copied has its root registered
  again by its next build. Deleting a worktree releases what only it rooted to the
  daemon's next collection. A large set is a tree of manifests, so a build that changes a few outputs
  re-adds little. Roots go through the local daemon only: a root is a link on the daemon's machine,
  so over `ssh-ng` it's refused. All of this is current, and `shikumi build` writes one generation per
  build.
- **Eviction.** Nix GC has no notion of least recently used, so Shikumi keeps a warm manifest of the
  outputs any worktree used recently, with its own last-used times in the per-user state database. An
  output stays rooted until it goes unused for the expiry, then the daemon's next collection can take
  it. Each refresh also drops the action index's rows whose output the store has lost. The
  mechanism is current; the scheduler that records hits isn't built.
- **Remote cache and builders.** Shikumi pushes to and substitutes from binary caches, and sends
  builds to remote daemons over `ssh-ng`, as an untrusted daemon user. Two things need the machine's
  admin, and Shikumi detects and reports each when it's missing: a Shikumi cache in
  `trusted-substituters` with its key in `trusted-public-keys`, and, for remote builders, Shikumi's
  signing key trusted by the remote.
- **Provenance.** Every output is either built by a sandboxed derivation or asserted by Shikumi: warm
  state, fingerprint reuse, or Shikumi running the compiler itself. Asserted outputs are never pushed
  to a shared cache until a sandboxed build confirms them. The records and the push path's refusal are
  current: a push is refused, and nothing uploaded, when a pushed output has no record, when anything
  in its closure or among the inputs of the derivations that built it is asserted, or when the cache
  is public and anything is marked. Pushing goes to a local file binary cache; substitution and
  signing are targets.
- **Confirmation** is current. An asserted output becomes built when the action that produced it,
  built as a derivation in its own output family, gives the bytes its record holds. Other bytes leave
  it asserted; an action in another family is refused before anything builds. An output family is
  the flags, incremental mode among them, that decide what bytes a unit's build gives.
- **State.** Provenance records and last-used times live in one per-user state database, which
  concurrent commands in any worktree write without losing each other's writes. Within a command,
  writes queued together commit together, each rolling back alone if it fails, and every commit
  reaches the disk. A newer Shikumi opens an older database by migrating it, and an older one
  refuses a newer database.

## Execution mechanism

| Capability                                                          | Status          |
| ------------------------------------------------------------------- | --------------- |
| Both executors behind one action record, scheduled as dataflow      | Current         |
| The owned sandbox on Linux                                          | Current         |
| One derivation per unit                                             | Current         |
| Falling back to derivations where the sandbox can't start, saying why | Current       |
| A crate's metadata and codegen as one process, its metadata released early | Current |
| One jobserver for the owned sandbox's programs and their threads    | Current         |
| Seeding a Rust unit's incremental state in the owned sandbox        | Current, Linux  |
| Every step's wait named in the build's trace, and a late one found  | Current         |
| The descriptor table grown before the build's threads start, so no growth waits a grace period | Current, Linux; verified on NixOS only |
| Room for a large workspace's open descriptors, its programs given back their own limit | Current, Linux; verified on NixOS only |
| Working in the user's memory root, within its bound, on disk when it's short or full | Current, Linux; verified on NixOS only |
| A build that never waits on the store for what it made              | Current         |
| Shikumi's cache: a front tier in memory, a disk tier, stable names and eviction | Current, Linux; verified on NixOS only |
| An owner's keeps at once, its landing and eviction off every build  | Current         |
| Every unit as a derivation on macOS                                 | Current, unverified on macOS |

Two executors run the same actions, and a language backend never knows which one ran a unit.

| Executor | Runs | Its outputs |
| --- | --- | --- |
| The owned sandbox | the edit loop on a developer's machine | asserted, local only |
| One derivation per unit | confirmation, CI, the push path and remote builders | built, shareable |

- **Dataflow.** A unit starts as soon as its own inputs have outputs, never by graph level, and at
  most a build's slot count of processes run at once, whichever executor runs them. A unit holds a
  slot only while its process runs, and a free slot goes to the unit with the most work still
  depending on it.
- **Stopping a build.** The first Ctrl-C stops a build's compilers at once, then saves what it had
  finished, handing its outputs to Shikumi's cache and keeping the sessions they left, and the next
  build reuses them. A second Ctrl-C ends it without saving: every unit's processes are killed, and
  the daemon stops its builds and drops what the build held. A build killed outright, or by a power
  loss, loses only its own unsaved work, and never leaves a row naming an output whose bytes aren't
  there.
- **Never waiting on the store for what it made.** A build asks the daemon only about store paths:
  its toolchain, its added inputs, its derivations, the outputs whose home is the store, and a
  generation write whose store part changed. What the owned sandbox makes goes to Shikumi's cache,
  read and written without the daemon, and reaches the store only when something asks the store for
  it: a unit built as a derivation, for its inputs, or a confirmation. While a build's compilers
  run, Shikumi writes nothing of its own beyond starting each unit and handing its output back; its
  hand-over, state records and kept sessions wait until its units are done. A worktree's ingest
  owner keeps the sessions an earlier build handed it as soon as it starts, beside whatever
  compiles, so the next build seeds each from its key's slot, then writes their snapshots and the
  generation the build left it.
- **Shikumi's cache.** One per user, in two tiers: the front tier holds each build's outputs where
  its runs left them, in the memory root when they ran there, and the disk tier, under
  `$XDG_CACHE_HOME/shikumi`, holds copies the owner lands there, hashed and synced, and the
  sessions' snapshots as files. Each output has a stable name there, which everything outside a build
  names: an executable's place under `.shikumi/bin`, and the paths a project model lists. A copy is
  checked against its recorded stats before a build binds it, a landing hashes what it copies, and a
  seed hashes a snapshot as it unpacks it; a copy that fails is forgotten and its unit runs again.
  A build leases what it reads, so the owner never releases a copy from under it, and two builds
  that make one output leave one copy and one name. The disk tier is kept within a bound read from
  the machine, the smaller of a tenth of its filesystem and half of what's free counting its own
  bytes, least recently used first, never what a registered worktree's kept generations list; an
  evicted output the store holds becomes the store's. A disk that fills leaves the rest in the front
  tier, naming the filesystem, and fails nothing. Landing and eviction run only while none of the
  user's builds does. A build's trace, and its owner's, name every store path the build added,
  held and rooted, so a reader can check that no output whose home is the cache reached the store.
  How it fits is in [the architecture](../explanation/architecture.md#shikumis-cache).
- **The memory root.** On Linux a build works in `/dev/shm/shikumi-<uid>`, a directory of the
  user's own on the memory filesystem: its run directories, the cache's front tier, and the
  worktree's incremental sessions, which keep their path in the worktree as a link. A worktree
  goes there when it first builds if 2 GiB are free on the memory filesystem and available on the
  machine, the reserve. A build that starts under the reserve keeps the worktree's sessions there
  and puts its run directories and the outputs it hands over on disk. The user's worktrees' sessions there stay
  within a bound, a quarter of the memory filesystem and an eighth of the machine's memory,
  whichever is less: past it the least recently built go to disk, and a worktree comes back once it
  fits. That moving, measuring and sweeping is the worktree's owner's last work. It runs only while
  none of the user's builds does: it looks before each file it reads, copies or removes, and
  stops for a later owner once a build starts. It checks each file it copies before and after,
  and holds builds off only to make a move's target and to land it, a short step each. A run
  whose output doesn't fit in memory, which its own words or the free space left say, runs again
  on disk, once, and the build's later runs go there too, their sessions staying in memory. A run
  whose session in memory runs out of room the same way runs again once with a session of its own
  on disk, unseeded. Where
  the memory filesystem forbids execution, executables and proc macros' dylibs are placed by copy,
  said by name, and a place still holding the copy an earlier build made of the same output is
  kept. A build's trace says where its work was, and why, in its build line's `memory`, and a unit
  that ran again on disk says why in its `ran_out`, or in its `session_ran_out` for its session. The
  memory filesystem's presence, size and limits
  are verified on NixOS only; where `/dev/shm` isn't one, or is too small, builds work on disk. How
  it all fits is in [the architecture](../explanation/architecture.md#the-memory-root).
- **No wait without a reason.** A build's steps start as soon as the data they need exists, and
  wait otherwise only for a resource that's full: every core busy, every pooled connection in use,
  the state database's write lock, a build slot, the room for unit work around a process, which a
  unit holds for its setup and for queueing its output and not while it waits for a slot or runs,
  admission, which bounds the units started and still running, a session's lock, the build's
  quiet, which work held until the last compiler ends queues for, the worktree's ingest lock, or
  one short step of the memory root's upkeep. Each step in a build's trace names what released it,
  and `shikumi-bench waits` names every step that started later than that allows once its
  runtime thread's wait for a CPU is taken off.
- **Open descriptors.** A build raises its soft limit on open descriptors to its hard limit as it
  starts, so a workspace of thousands of crates doesn't run out at the usual soft limit of 1024,
  and every program it starts that doesn't set its own limit gets back the soft limit the build was
  given; `shikumi ingest` sets its own. Under a hard limit of
  1024, or where raising it is refused, the build runs at the limit it was given; one that runs out
  there fails saying its limit, its hard limit and how to raise it.
- **The owned sandbox.** Shikumi runs the unit's program itself and keeps its output in Shikumi's
  cache, addressed by content. A unit sees only its declared inputs and their closure, read-only, and the program sees
  what a daemon's Linux sandbox would show the unit's derivation: the same arguments, environment,
  output path, working directory, user and `/etc`, though not the daemon's empty list of
  supplementary groups, which an unprivileged sandbox can't drop. It has no network and gains no
  privilege, and nothing it starts outlives it, its slot or Shikumi's process. Each build slot keeps
  one sandbox for the build and changes what its next run sees by the inputs that differ, so a
  run's mounts follow what changed and the rest of what it reads costs a lookup each. Nothing a run
  leaves, in the filesystem, the mount table, its inputs' binds, a process, an IPC object or a
  keyring, reaches the next run in its slot, and an output is taken whatever permissions its
  program left on it. An owned run's output is a directory the engine makes in its run directory,
  in the memory root or on disk, before the program starts; an action that writes a file as its
  output is built as a derivation, and the build says so. What a program writes in the store
  directory beside its output is kept in its slot's view, at most 64 MiB and an inode per KiB of
  that, and a program past either fails naming the bound it reached. A build keeps the outputs it
  wrote until it returns, then hands them to the cache, and sets aside what's left for its engine's
  remover, so no removal runs beside a unit's compile, as
  [the architecture](../explanation/architecture.md#execution) states. It needs unprivileged user
  namespaces and Linux 5.12 or later, and builds against the local daemon's store.
- **Where the sandbox can't start**, every unit runs as a derivation, and Shikumi says which
  restriction stopped it and what would lift it: Ubuntu's AppArmor restriction, on by default from
  24.04, `kernel.unprivileged_userns_clone`, `user.max_user_namespaces`, or a kernel without user
  namespaces.
- **macOS.** There's no per-unit sandbox on macOS, since no Seatbelt profile provides one, so every
  unit runs as a derivation there.
- **One derivation per unit.** The daemon builds each unit in its own sandbox, and its output is
  re-addressed by content. Batched derivations aren't provided.
- **Fused pairs.** In the owned sandbox, a crate's metadata unit and codegen unit run as one rustc
  process, which holds one build slot: the metadata unit is done, and its dependents start, once the
  `.rmeta` is written, while codegen goes on. From an empty start its output is the bytes a
  derivation stopped at the `.rmeta` gives; a seeded one is its own, as below. One derivation per
  unit runs the two apart, and a trace says which units ran fused.
- **Jobserver.** Every program the owned sandbox runs holds a token of one pool its command
  shares, a token per core, and rustc takes one more for each codegen thread beyond its own, so
  programs side by side don't oversubscribe the machine. The Rust builder holds one only while
  rustc or a build script runs, taking it just before that starts. A derivation the local daemon builds is
  told its share of the machine's cores, at least one, never through anything its hash covers, and
  one confirming an output beside the owned sandbox holds that many of the pool's tokens. So
  whatever one command runs side by side stays within the machine's cores, even on a daemon whose
  `cores` is 0, unless the command is given more slots than the machine has cores. A derivation
  built over `ssh-ng` is told nothing: that daemon's machine has cores of its own, and its own
  settings decide. Telling a local build its cores tells the daemon every other setting that request
  carries too, such as `max-silent-time` and `substitute`, so Shikumi tells it what the client's Nix
  configuration says, as `nix build` does: a daemon whose own settings differ from the client's gets
  the client's for Shikumi's derivation builds, as it does for `nix build`.
- **Named libraries.** A Rust unit reads each library at a path named for the library's unit, in
  the store directory beside the inputs, never at the library's store path, so an edit that
  rebuilds a library leaves the path every dependent reads it at as it was. The owned sandbox binds
  it there read-only, as one more input that follows what changed between runs; under a derivation
  the Rust builder makes it a link in the store directory the daemon's sandbox gives the build.
- **Reach nodes.** A Rust unit's action names only its direct libraries and their nodes, small
  files the engine writes, each naming one library's direct libraries and their nodes. The builder
  gives rustc every library the nodes reach, and the owned sandbox shows the program each of them
  at its named path, so making a unit's action costs what its direct dependencies cost, and a
  no-op grows with the crates rather than with what each one reaches.
- **Transport.** Both use the worker protocol over the local daemon's socket by default. A build
  reads the client's Nix configuration only once a derivation build needs it.

The build graph's capabilities above hold whichever executor ran a unit. The conformance checks build
the same actions with both on every implementation, each from an empty start, and compare the bytes;
for Rust that's a generated workspace whose test binaries then run.

## Languages

The cut points are the ones known so far.

| Language        | Cut points                                                                                  | Status          |
| --------------- | ------------------------------------------------------------------------------------------- | --------------- |
| C               | header discovery, compile to `.o`, archive for shared layers, check steps gating link, link | Accepted target |
| Rust, per crate | metadata, codegen, build scripts, proc macros built for the host, link                      | Current         |
| Kotlin and Java | per source set, with ABI-jar cutoff through `jvm-abi-gen`                                   | Accepted target |
| Python, Nushell | format, lint and test steps; no compile                                                     | Accepted target |

- **C.** Assembly and preprocessed `.i` output aren't worth a unit each. clang and gcc are separate
  toolchain identities.
- **Rust.** Per crate is the baseline, not the end state: the goal is granularity below the crate. A
  Cargo workspace builds through `shikumi build` from `cargo metadata` and `Cargo.lock`, with
  Cargo's dev profile at opt-level 0, incremental state for path packages on Linux, and lld as the
  linker there, and two clean builds from different checkouts give the same bytes. The units are the
  ones Cargo builds for the selection below, each with the features Cargo builds it with; doctests
  aren't built. A test that uses its checkout at run time through the manifest path baked in at
  compile time, by writing beside its sources, updating snapshots or reading files outside its
  package, doesn't behave as it does under Cargo: its `CARGO_MANIFEST_DIR` is its package's source
  in the store, which is read-only and holds the package's files Git tracks and those its sources
  name, so a test that only reads its package's own files finds them. With `--tests` or
  `--all-targets`, a test or bench that reads `CARGO_TARGET_TMPDIR`
  at compile time fails the build with rustc's "not defined at compile time" error; `shikumi build`
  without those flags is unaffected.
- **Kotlin and Java.** Pinned downloads and binary patches are derivations. Until native JVM support
  lands, Gradle may run as one opaque offline step.

### Building a Cargo workspace

`shikumi build` builds the workspace a `Cargo.toml` names, through the local daemon, and roots what
it built in the workspace's next generation under `.shikumi/roots/`. Built in the owned sandbox, it
returns once its units are done and their outputs are in Shikumi's cache, and the worktree's
ingest owner, which it starts and hands what it holds across its exec, keeps and publishes its
runs' sessions, writes the generation where it changes what the store roots, and lands the cache's
outputs on disk; the next build reads what the last one made from the cache straight away, and
`shikumi ingest --wait` waits for all of it. It counts the work products reused by the sessions
it kept itself, and the owner counts those of the sessions it was handed, in its log and its
trace. It prints each binary and test executable it made, with the package directory Cargo runs
a test from, at its stable place under `.shikumi/bin/`, a link to its output's stable name in the
cache, made only where the place doesn't already name it. It builds with the toolchain
the `shikumi` package ships, or the one `--toolchain` names. `--trace` writes the build's trace and
`--rust-project` its `rust-project.json`. It selects targets as Cargo does:

| Selection       | Builds what this Cargo command builds                                   | Status  |
| --------------- | ----------------------------------------------------------------------- | ------- |
| default         | `cargo build`: libraries, binaries, build scripts and proc macros       | Current |
| `--tests`       | `cargo test --no-run`: the default targets, examples and test harnesses | Current |
| `--all-targets` | `cargo build --all-targets`: every target, tests and benches as harnesses | Current |

Running the tests it built belongs to the `test` verb, under [steps, verbs and
tasks](#steps-verbs-and-tasks).

| Capability                                                                         | Status  |
| ---------------------------------------------------------------------------------- | ------- |
| A plan taken from the plan cache when nothing Cargo's planning reads has changed   | Current |
| A workspace member's `[lints]`, given to its units as Cargo gives them             | Current |
| What a unit's compiler printed, such as its warnings, shown with the build         | Current for the owned sandbox |

- **Lints.** Each unit of a workspace member takes the lint flags Cargo 1.99.0 gives it for the
  member's `[lints]`, its own or the workspace's it inherits, so a crate Cargo refuses for a denied
  lint is refused, naming the lint. A package outside the workspace builds with its lints capped,
  as `--cap-lints allow`.
- **What a compiler said.** A unit the owned sandbox ran prints what its compiler said, its
  warnings among them, before the build's summary. A unit built as a derivation, or reused, prints
  nothing of it.
- **The plan cache.** A build whose plan's inputs all hold starts neither Cargo nor rustc. A
  workspace whose plan can't be keyed, such as one with a config's `paths` overrides, a build
  target set, an `@file` in rustflags or a `**` member pattern, is planned by Cargo every time, and
  the build says why on stderr. The [architecture](../explanation/architecture.md#language-backends)
  lists what the key holds.

### What a unit is built from

| Capability                                                                 | Status          |
| -------------------------------------------------------------------------- | --------------- |
| A package's source: the files Git tracks, and any file its sources name     | Current         |
| A compile built again only when a file it read changes                      | Current, Linux  |
| A build script run again as Cargo runs it again, by its `rerun-if` lines    | Current, Linux  |
| A source's files hashed only when their stat changes                        | Current         |
| An edit sends none of its package's source unless an output names it        | Current, Linux  |
| A shared generic supplied by a registry crate before any path package       | Current         |
| Variables projects and toolchains declare, given to a unit's build          | Limited, waits on declared variables reaching builds |

- **The source.** A path package's source holds its files Git tracks, less `target`, hidden entries
  and nested packages, and every existing file rustc can reach from the package's crate roots: a
  module declared without a body, where rustc looks for it from the file that declares it,
  `#[path]` ones included, and an `include!`, `include_str!` or `include_bytes!` of a literal path
  or of `concat!(env!("CARGO_MANIFEST_DIR"), ...)`. So an untracked editor backup, credential or
  scratch file beside a module's real place never reaches the store, and a new module, included
  file or crate root is built before Git knows it. A module declared in a file only an `include!`
  pulls in reaches the compile once Git tracks it. A file only a macro or a proc macro names otherwise reaches the compile once Git tracks it,
  and before then the compile fails naming the file. A symlink is held as itself, never with what it
  points at. A package outside a Git repository holds every file in its directory, less the same
  entries; Git failing inside a repository for any other reason stops the build with Git's message.
- **Rebuilt for what it read.** A README or a file under `tests/` is in the package's source, and
  an edit to one rebuilds only the units that read it, as Cargo does: an integration test reads its
  own file, and a library its modules and includes. A unit is found again by what rustc's dep-info
  says it read, by whichever path rustc opened it. A unit whose output names its source's store
  path, a test that builds in `CARGO_MANIFEST_DIR` to read its files at run time say, or one whose
  code reads `CARGO_MANIFEST_DIR` itself through `env!`, is built again for any change to the
  source, so it reads the source as it is. A library's metadata and codegen are found this way only
  together, so nothing ever compiles against one crate hash and links against another. Whatever a
  build runs on a unit found this way is asserted, local only, until it's built from the unit's
  own action.
- **Build scripts.** A run that printed `rerun-if-changed` or `rerun-if-env-changed` lines runs
  again when a declared file, or a file under a declared directory, changes, or a declared variable
  does; one that declared a missing path runs on every build, as Cargo runs it. A run that printed
  none runs again when any of its package's files changes. A declared variable a script reads is
  one its action gives it, or one the build's executor sets itself, such as `HOME`. A declared path
  outside the package's source, such as a system header, decides
  nothing. A script reads only what its package's source holds, so a file it reads without declaring
  it, outside the package or untracked inside it, isn't there for it.
- **Variables.** A unit's build never sees `shikumi build`'s own environment. Variables projects
  and toolchains declare under `env` don't reach a unit's build yet: that waits on declared
  variables reaching builds, which [shells](#shells) owns. Until then, a build script sees none of
  the caller's variables, and the build names each one a script declared that the caller has set,
  once, with the crate whose script declared it and never its value. When declared variables reach
  builds, this reopens.
- **macOS.** A compile there doesn't say what it read, so any change to its package's source
  builds it again.
- **Sources kept on disk.** In the owned sandbox, a unit reads a source an edit changed from its
  tree, made in its NAR's order, unless its package runs a build script or a compile of it loads a
  proc macro: that code may list the source, so its units read it at its store path, and an edit
  to it is sent to the store. Either way the build adds the source to the store at its start,
  before any unit runs, so a program that reads its package at run time finds it there; a build of derivations, and any build
  off Linux, adds it first too. Builds of different selections keep each other's kept sources.
  Confirming an output whose sources the store has lost fails, naming them.
- **Generic supplier.** Verified for the toolchain the flake pins only. A toolchain set through
  `SHIKUMI_RUST_TOOLCHAIN` whose crate ids rustc derives differently still builds correctly, and
  an edit to a path package may then move a shared generic's supplier.
- **Hashing.** A file is hashed only when its stat changes, under a racily clean rule stricter than
  Git's, and a source's NAR only when its files do. Neither a file nor a source's NAR is ever whole
  in memory.

## Rust below the crate

| Capability                                                  | Status                             |
| ----------------------------------------------------------- | ---------------------------------- |
| Seeded incremental state for dev builds, on Linux           | Current                            |
| Seeded incremental state on macOS                           | Limited, waits on a macOS mechanism |
| Cross-crate reuse on an interface hash                      | Limited, waits on upstream rustc   |

- **Seeded incremental state.** A dev build of a crate starts from the session an earlier compile
  of it left, so an edit reuses rustc's work inside the crate: the worktree's own latest session
  first, and the latest snapshot when the worktree has none. It runs on plain stable rustc,
  with Cargo's codegen-unit count and the lld linker. There's no custom codegen driver.
  `shikumi build` says how many units it seeded and from where, when it doesn't seed and why, and
  what went wrong with a session, which costs speed and never fails a build. A crate whose build
  script generates code or sets variables seeds like any other.
- **Sessions are trusted input.** rustc doesn't verify its incremental cache, so only Shikumi
  produces sessions, a worktree's own is checked against the stats of its files recorded when it was
  kept, so a session written after it was kept, a file changed, added or removed, is a miss, and a
  snapshot against the hash recorded with it, as it's unpacked. Only one a sandboxed build produced from an
  empty start may be shared. A session is used only for the same crate, toolchain, target, flags,
  features, cfgs and the environment variables the crate read; anything else is a miss.
- **Warm-built outputs are asserted** and local. A seeded output is deterministic for its session
  but usually not what a build from an empty start gives, as with Cargo: a reused object keeps the
  line-table checksum of the source it was compiled from, so its debug info can name the earlier
  file's checksum. A confirmation, or the unit's next build from an empty start, replaces it; builds
  with different flags never confirm each other.
- **macOS** builds Rust per crate without incremental state and reports seeding as not supported,
  because seeding needs fixed paths that only the Linux sandbox gives.
- **Across crates** nothing is reused: rustc records each dependency's crate hash in a dependent, so
  reuse waits on rustc recording the public-API hash there instead, so a dependent rebuilds.

## IDE project models

| Capability                         | Status          |
| ---------------------------------- | --------------- |
| `rust-project.json`                | Current         |
| `compile_commands.json`            | Accepted target |
| A project model for JVM IDEs       | Accepted target |

Every compiling backend also generates the IDE's project model, because the IDE can't read it from a
build tool Shikumi has replaced: `compile_commands.json` for clangd, `rust-project.json` for
rust-analyzer, and a project model for JVM IDEs. `rust-project.json` comes from a finished build,
which `shikumi build --rust-project` writes, with
a workspace member's crates rooted at its files on disk, the standard library from the toolchain's
sources, and each build script's `OUT_DIR` and each proc macro's library at their outputs' stable
names in Shikumi's cache, so writing it waits for nothing; a proc macro whose copy is on a
filesystem that runs no programs is named at a copy of its library under `.shikumi/proc-macros/`.

## Steps, verbs and tasks

Status: accepted target.

- **Projects declare steps, never tasks.** Shikumi derives the tasks.
- **Verbs** are derived aggregates over steps. The defaults are `fmt`, `check`, `test`, `gate` and
  `gate-full`; a repository can rename them or add its own. The root verb aggregates every project and
  the remainder.
- **Ordering and selection are separate.** `after` orders steps within a run and never pulls a step
  into it. `afterVerbs` expands to every step a verb selects. A step that waits for a verb selecting it
  is refused.
- **Resource classes.** A step can be exclusive or shared within a run, and can hold named checkout
  resources as locks, taken in a fixed order. A lock is never an edge.
- **Requirement tags.** Free-form tags such as `gpu` or `display` reach the scheduler. The vocabulary
  belongs to the repository.
- **Lease hook.** A step class can be wrapped by a lease provider the repository names. Shikumi
  doesn't ship a lease.
- **Cached steps.** A step with fully declared inputs becomes a derivation and is skipped when they're
  unchanged.
- **Cached tests.** A test target is a derivation, so an unchanged test with unchanged inputs isn't
  run again. Execution follows nextest's model: list the tests, run each in its own process, partition
  stably.
- **Output.** A step's output is visible on success as well as failure.
- **Declared outputs.** A step declares the paths it writes, and two steps declaring overlapping paths
  are refused with both named.
- **Generated files.** A repository can declare files generated from the registry, such as
  CODEOWNERS. Shikumi writes them and a check reports drift.
- **Commands.** Named entry points on the shell's path, with argument forwarding and optional typed
  parameters.

## Shells

| Capability                                                                | Status          |
| ------------------------------------------------------------------------- | --------------- |
| Environment variables declared on projects and toolchains, each once      | Current         |
| Those variables reaching shells and steps                                 | Accepted target |
| Everything else below                                                     | Accepted target |

- **Activation replaces the path.** The caller's PATH doesn't leak in, and nothing is appended.
- **Environment variables** are declared under `env` on projects and toolchains: text, or where in
  a catalog package a variable points, `{ package = "jdk"; path = "lib"; }`, which the toolchain
  context resolves. A shell gets each variable from one place, so a second definition among a
  shell's sources is refused with both files named. A project's variable and a toolchain's variable
  of the same name are two definitions like any other: there's no precedence between them. The
  global composition's shell holds every source, so there each variable has one definition across
  the repository. `PATH` is refused: the shell sets it from its packages. The registry document
  carries every variable's name and value. They reach shells and steps alike,
  which is a target.
- **Entry tasks and banner.** A project can declare steps that run on shell entry, and a banner.
- **Cached entry** in 0.2 s or less when nothing changed. Invalidation is exact.
- **Focused and global** shells follow the compositions.
- **Shells for the user's shell.** Bash, zsh and fish at least.
- **Entry refuses invalid declarations** instead of opening a shell over them.

## Services

Status: accepted target.

- **User-level services.** A project declares long-running workers that run in the checkout: started
  by name, foreground or background, one instance per worktree, stopped with SIGTERM and then SIGKILL
  after a timeout. A service runs without entering the shell.
- **Readiness, dependencies, logs and restart policy** are part of a service declaration. Background
  services run under a per-worktree Shikumi supervisor that applies the restart policy, so restarts
  work whether or not a Shikumi command is running.
- **Native services.** Shikumi provides the unopinionated ones most repositories need. A project
  declares its own by pointing at a program. A doc tool is a service the repository declares, not one
  Shikumi ships.
- **Soft pre-run services.** A bounded advisory service can run before steps without ever failing a
  verb.

## Hooks

Status: accepted target.

- **Derived from the registry.** Per-project format and lint hooks, scoped to the project's directory,
  plus remainder hooks. Each staged file is checked by exactly one format hook and one lint hook.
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

## Testing Shikumi itself

| Capability                                                                           | Status          |
| ------------------------------------------------------------------------------------ | --------------- |
| Nix evaluation and module behavior tested in pure Nix with nix-unit and flake checks | Current         |
| Rust behavior tested with nextest                                                    | Current         |
| Store paths, transports and cutoff conformance-tested against all three, on Linux    | Current         |
| Benchmark fixtures                                                                   | Current         |

The gate's `nextest` check runs every workspace test, the checker's included. Its `declarations`
check runs the declaration layer's nix-unit tests against fixture repositories and in each module
system. The `registry-no-builds-*` checks, one per Nix implementation, hold the declarations each
implementation serializes from them to one tracked reference, and the checker's tests hold what
those declarations give: the document and the rendered findings. For a fixture whose declarations
fail to evaluate, each implementation's failures have to classify as one tracked reference, every
project evaluated beside the others on one core has to match it evaluated alone, and a fault
planted in a copy of the layer has to come back as a Shikumi bug. `registry-cli` and
`registry-worktrees` run the packaged `shikumi` on them, and `declarations-reference` holds the
generated reference page to the vocabulary, as [the root AGENTS.md](../../AGENTS.md#gates) lists.

### Store conformance

Status: current on Linux; unverified on macOS.

Every store path Shikumi computes has to equal, bit for bit, what each Nix implementation computes,
and both store transports, early cutoff and roots have to work against each one as a user the daemon
doesn't trust. The gate checks that against four implementations, each in its own NixOS VM:

| Implementation  | Version | Built from                                  | Worker protocol |
| --------------- | ------- | ------------------------------------------- | --------------- |
| CppNix          | 2.35.3  | the pinned nixpkgs                          | 1.37            |
| Determinate Nix | 3.24.2  | its source tag, with nixpkgs' Nix packaging | 1.37            |
| Lix             | 2.95.4  | the pinned nixpkgs                          | 1.35            |
| Lix             | 2.96.0  | the pinned nixpkgs                          | 1.35            |

Each implementation's test boots a VM for each transport, and in each a user the daemon doesn't trust
runs `shikumi-conformance` once: through the Nix CLI, through the worker protocol on the daemon's
socket, or through `ssh-ng` to its own machine as the same user. The three run at once, since each
has a store of its own: a run reads its whole store and collects it, which would cut across another
run's work in a store they shared. Each run computes paths with the derivation crate, sends them through its transport
and records its value beside the daemon's for every check:

- **`.drv` paths and the file's exact bytes**, for derivations with no inputs, input sources, input
  derivations two levels deep, several outputs, flat and recursive fixed outputs, a fixed output with
  inputs, inputs that share a hash modulo, and every string escape the `.drv` format has.
- **Output paths**, as a real build of each derivation reports them, and each output's NAR hash. One
  derivation is built alike in all three runs, and the VM test checks that their reports agree on it.
- **Content-addressed source paths**, with and without references, as the daemon registers them. A
  path computed wrong is refused, and an output that refers to itself is refused as a source.
- **NAR reads**: a built output's NAR, streamed back, hashes as the bytes its build wrote.
- **Early cutoff**: a unit rebuilt from a changed derivation with the same bytes re-addresses to the
  path it had, sending no NAR bytes, so its dependent's `.drv` is the one already there and its output
  is valid with nothing built. A changed output gives a new address and a dependent that has to build.
  An output that refers to itself is refused, naming it, and nothing is registered for it.
- **Cancellation**: a build whose future is dropped stops its builder, and its output never appears.
- **Holds**: a path held by a hold survives a delete until the hold is dropped. A unit built as a
  derivation while its `.drv` is deleted between its add and its build, and its output between its
  build and the read that re-addresses it, with every idle pooled connection retired at each point,
  still builds, and both paths stay. The CLI transport holds through `nix-store --serve --write`.
- **Net zero**: a build of units new to the store, under each executor, gains the store exactly the
  paths its trace names as added, and deleting those, as a benchmark job deletes its own, leaves
  the store with the paths it had before, on the CLI and the daemon socket.
- **Roots**: a manifest rooted through an indirect root keeps itself and everything it names through
  a collection that takes an unrooted control added the same way. Of three root generations in a
  worktree that keeps two, the oldest's own paths are collected. A deleted worktree's dangling root
  goes, taking only what nothing else roots. In the warm manifest, an output hit again stays and an
  expired one is collected. Over `ssh-ng` the root is refused.
- **Push**: an asserted output is refused and stays out of the cache; a built one is uploaded to a
  local binary cache, and the implementation's own `nix store verify` reads it back.
- **Executors**: the overhead fixture's empty output, a unit reading it, a unit writing everything a
  builder sees, and a fixture crate compiled at opt-level 0 give the same output path from the owned
  sandbox as from one derivation per unit. The owned sandbox starts as the untrusted user.
- **Confirmation**: an asserted output rebuilt in its own family with its bytes is confirmed, one
  rebuilt with other bytes isn't, and an action in another family is refused.
- **Fallback**: in a process the kernel refuses a user namespace, the engine falls back to
  derivations, says why, and gives the same outputs.
- **Ctrl-C**: a build interrupted while a unit runs, through either executor, leaves none of the
  unit's processes running, and the output its build held isn't a root.
- **Trust**: the daemon reports the user as untrusted, on the socket and on the far side of `ssh-ng`.

The owned sandbox binds its inputs from the machine's own store, so the executor, confirmation,
fallback and Ctrl-C checks run on the socket and the CLI; over `ssh-ng` the derivations alone run.

What each daemon answers a user it doesn't trust, from the runs on the socket and over `ssh-ng`:

| Operation                                                   | CppNix 2.35.3 and Determinate Nix 3.24.2 | Lix 2.95.4 and 2.96.0 |
| ----------------------------------------------------------- | ---------------------------------------- | --------------------- |
| Add a content-addressed path, with references or without   | accepted when the address reproduces     | the same              |
| Add a `.drv`, then build it                                 | accepted                                 | the same              |
| Build an input-addressed derivation it's sent whole         | refused, whether or not it's in the store | the same             |
| Register an indirect root                                   | accepted                                 | the same              |
| Collect garbage                                             | accepted                                 | the same              |
| Make a permanent root on the daemon's side                  | refused on the socket, accepted over `ssh-ng` | no such operation |

Shikumi relies on the first five, which are checks; the last two rows are notes. A permanent root
goes through over `ssh-ng` on CppNix and Determinate Nix because their `nix-daemon --stdio` runs
operations itself, as trusted, against the daemon behind it, which still judges each path it's sent.
Shikumi makes the link and registers an indirect root instead, the same on every implementation.

The harness exits non-zero when any value differs. `--perturb <case>` alters one case's computed
values, and `--remove readdressing` or `--remove root` leaves that step out, to show the checks fail.
A run that can't write its report, as on a full disk, exits 2 naming the stream and why, after its
own error. Each run marks its work directory unfinished until it ends: a run that finds an earlier
run's mark fails its `earlier-run` check, naming that run's transport, so a failure an earlier run
left behind in the same work directory reads as such.

The socket's VM has 4 GiB of memory, since the memory root's case runs only there and needs 2 GiB
available, and the CLI's and `ssh-ng`'s have 2 GiB. Each VM prints its guest's memory peak beside its
report. Each has a 1536 MiB disk, which holds the most a run keeps on it at once,
its Rust cases' work directories together, with room to spare. The VMs keep no core
dumps: the CLI's wrong-address case has `nix copy` add a path that all four abort on, by design, and
that process's core would fill the disk. The crash is still logged.
The checks need KVM, so they don't run on macOS. The Determinate Nix build leaves out its wasm
builtins, Sentry and OpenTelemetry, none of which touch the store.

## Benchmark fixtures

Status: current.

Every candidate's and every backend's speed claims are measured with the same fixtures, as
[the philosophy](../philosophy.md#speed-is-measured-not-claimed) requires. `shikumi-bench`, in
`bench/`, provides:

- **A seeded Cargo workspace generator.** Crate count, depth, dependencies per crate, modules,
  functions and the share of generic functions are tunable, with an optional large crate. A seed gives
  the same bytes on every release, and generating prints the fixture's digest.
- **A checkout fixture.** A commit of a real repository, built as a developer's checkout of it is.
  Its directory holds the repository and, for each edit, the file it rewrites and that file's whole
  contents after it, applied in the scenarios' order, so two edits to one file stack. It can't be
  regenerated, so a record names the commit, a digest of the tree it built and, for each edit, the
  file, a digest of its contents and how many packages it rebuilds, which come from Cargo's own
  unit graph for the selection's command. A round builds the commit afresh with a salt of its own,
  an unnamed const and a `#[used]` static of the crate's own test build that every package's
  library and binary roots end with, where its manifest puts them or otherwise where Cargo finds
  them, `src/lib.rs`, `src/main.rs` and `src/bin/`, so its sources and every output built from them,
  binaries included, are new to the store while every binary links what it would unsalted; a
  workspace member the salt doesn't reach is refused. Both candidates resolve registry crates offline from a Cargo home
  given with the checkout.
- **An overhead fixture.** A graph of units whose builders do nothing but write their output, so a
  measurement of it is the floor cost an executor adds per unit: wide for throughput, a chain for
  latency, or fan-in, where each unit takes the units 1, 2, 4, 8 and so on before it and so reaches
  every earlier one, for a unit's cost against its reach. Its outputs are empty or a given size,
  such as a library's or a linked test's, made of the unit's own static program copied end to end
  and cut there, so what an executor hashes, scans and adds is a binary's bytes, with the one
  reference to an input that the program's own path gives, and the graph names how they're made.
- **The Cargo baseline.** Plain Cargo builds a generated workspace in place, each build reusing the
  session the previous one left, through six scenarios: cold, no-op, a private function edit, a
  public signature edit, a public function added to the hub, which changes its interface and
  nothing it already instantiates, and an edit to a file in the hub's crate directory that rustc
  never reads, whose rebuilt output is byte-identical. It runs with incremental compilation on and
  off, and builds
  the target selection it's given with the Cargo command `shikumi build` plans that selection from.
- **The result record.** One JSON line per measured build, in a published schema at version 17.1, so
  comparing a candidate with the baseline is a join on the record's fields. Each record names the
  commit that measured it, which run of its campaign it came from and, for a candidate with build
  slots, how many; one without them is refused. A Rust build names its target selection, and rows
  compare only within one. It carries its wall time and the job's CPU time, the job's own cgroup's and the daemon's
  together, so a build is charged for its work wherever it ran, with Cargo's process tree beside
  it and the whole machine's CPU over the same window, so the load it ran under shows. The
  daemon's cgroup is charged whole, so the figure is the build's alone only while nothing else
  uses the daemon; `cores record` gives each daemon connection a row of its own. A counter that
  went backwards over the window is refused. The job's figure is null where the cgroups can't be
  read, and the bar refuses to measure without it; the daemon's cgroup is given with
  `--daemon-cgroup`. It also
  carries the most
  memory the bench's cgroup held at once over the build, from its `memory.peak`, the machine
  around the build, its available and free memory and free swap as it started and the pages it
  swapped and the time its tasks stalled on memory and on I/O over it, a bucket per
  kind of step the build paid for, and the outcome its scenario claims: units built and skipped
  against the fixture's model, bytes sent, what its outputs are held to, every step of its
  trace that started later than its recorded reasons allow, and which version that trace was:
  the bench reads its own trace version and the older ones whose lines it still reads. It reads
  its own older record versions too, and a verdict over one says which version it read and what
  that version charged a critical path's waits to. An
  executor's outputs
  equal a reference built from an empty start, unless a seeded run made one of them, in the build
  or in an earlier one it kept it from, which the record says rather than compare, since a seeded
  output differs from an empty start's by design; Cargo's have no reference. A row whose units
  compile incrementally says what they started from: how many were seeded, how many of its outputs
  a seeded run made, the work products their sessions hold and how many of those rustc reused.
  A short-memory row's Shikumi record names its memory filesystem: its size, a quarter of which
  holds the edited sessions it was sized from, the round's public-signature edit's as that build's
  owner measured them; the filler the bench planted before the timed build, so the reserve fails
  as something else holding memory makes it fail; and what it had free as the build started,
  which has to be under the reserve. Beside them are the worktree's sessions as a command in the
  row's namespace read them as the build returned and once its owner was done: the link to them,
  the memory root's record of them, and their blocks counted at each path and at each file once.
  A Shikumi row that untimed builds came before says whether an owner of its worktree was at work
  as it started, as the worktree's running lock said.
  Every candidate's model of an edit is the same: a crate rebuilds when a file rustc read for it
  changed or a crate it depends on rebuilt, never for a file rustc didn't read. A build that finds
  every unit by its reads, a no-op or one after an edit to a file no unit read, pays only its
  action index, its plan, a scan of the sources and its derivations, since it may need no daemon
  at all. A Rust workspace's unit is a crate, built when any of its units ran, and the backend's
  compiles and links, or its derivations, number at least the crates built. A checkout validates
  only against its repository, which `validate --checkout <label>=<dir>` names. Scenarios cover
  the Rust fixtures, the overhead fixture's per-unit overhead, latency floor and cost against
  reach, substitution, garbage collection and path registration.
- **The Rust backend through the product.** `shikumi-bench backend` times `shikumi build` on
  generated workspaces with either executor, as the baseline times `cargo`, and appends a cold
  record per build. Each build's workspace is new to the store and its state directory its own, so
  every unit runs and none is seeded. Its buckets come from the command's trace, its outputs from
  its state database, and an untimed build by the other executor, with its own state, is the
  reference its outputs are checked against.
- **The bar against Cargo.** `shikumi-bench bar` takes `shikumi build` and Cargo with incremental
  on through every Rust scenario in the same rounds. `bar rust-workspace` generates each round's
  workspace from the run's seed plus the round, and `bar checkout --fixture <dir>` builds a checkout
  fixture's commit salted with the run's salt plus the round. `--second-checkout`, with its own
  `--second-shikumi` and `--second-toolchain`, times a second Shikumi build in the same rounds,
  refused as the first is when its checkout doesn't build it, so two builds of Shikumi are compared
  under the same load. Either way a round is a committed Git repository for each candidate, which
  it builds in place, each edit stacked on the last as the baseline stacks them, with a state of
  its own for each Shikumi build, and for each Shikumi build one more for the reference builds its
  rows are held to. Its reference builds run once its timed builds are done, side by side, each
  building a copy of the state its row built, taken before an edit changed it, and sharing the
  cores between them, as many at once as there are and each with its share of the slots, since a
  build opens a daemon connection for each slot and a daemon's socket refuses past its limit. Builds with the same toolchain give the same outputs for the same source, so
  each Shikumi build's copy and its reference copy end every crate root with a static of their
  own, which no program reads and which changes each output and nothing else of the work; Cargo's
  copy has none. A round whose Shikumi builds recorded an output at the same store path is
  refused, naming the paths, since the second would have built over the first's outputs. The
  candidates take turns inside a scenario, the first turn moving on with each scenario and round so
  each goes first as often as any other, and no two measured builds overlap. The disk takes every write before each
  timed build, outside its timer, so no build pays for the one before it. After the edits, each
  candidate builds back to back twice for the leaf and twice for the hub: an item the workspace
  never had goes into the edit's file, a private function for the leaf and a public one for the
  hub, a build follows, another item goes in at once, and the timed build follows with no pause,
  so its wall holds whatever it waits for of the first build's owner. Five rows then build copies
  of the round's fixture of their own, written before their builds, each with a state of its own
  and a salt past every copy before it: a one-function edit straight after the copy's cold build;
  a no-op straight after it; the third build of a cold build, an edit's build at once and another
  edit's at once, so it starts while the cold build's owner still copies; a cold build of a
  second Git worktree of the copy once the first's cold build and its owner are done, which
  Cargo builds as a cold build of its own copy; and public-signature on a memory filesystem of the
  row's own, a user and mount namespace's with a filesystem mounted over `/dev/shm`, sized from
  what the round's cold build's sessions took so the reserve holds as its cold build starts and
  doesn't as the edit's does, which the row refuses to time otherwise. Each is held beside a
  control among the bar's rows: the one-function edit, the no-op, the cold build and the
  public-signature edit. A Shikumi row records
  how long its worktree's owner was waited for after the build, outside its timer. Every row carries the
  job's and the machine's CPU over its window, and a round's records are written only once the round is measured
  whole. Once they are, the round's trees go, and so does what its builds put in the user's memory
  root; what they added to the store is gathered and, with every other round's, deleted in one
  `nix store delete --skip-live` call as the bar ends, however it ends, outside every timer, so a
  bar ends with the store and the memory root as they began; a path something else roots stays.
  Each round says on stderr how many store paths it added and the bytes they take. `bar
  --stop-at-used <path>=<bytes>` holds a round back from that many bytes in use on the filesystem
  the path is on, counted as `df` counts them: before a round that would reach the stop, with as
  many bytes added as the most any round before it added, the bar deletes what the rounds before
  it gathered, in one call, says what that freed, and goes on; a round that would still reach the
  stop isn't started, and the bar deletes what its rounds added and fails naming the stop. `bar --row
  <scenario>` times only the rows given, with the cold row they measure against: a row of the
  round's own copy with every row before it there, since it builds on them, and rows in a copy of
  their own other than the short-memory row, which is sized from a row of the round's own copy.
  The cold runs and the overhead measurements do the same for each iteration.
- **The bar's verdict.** `shikumi-bench verdict` reads the bar's records and gives a row for the
  cold build and each edit: the medians and ranges of wall time for both candidates, both sides'
  CPU as the machine's, how many of the rounds Shikumi won, and the same row from the last
  campaign's records, which `--baseline` names. A fixture names its row by its shape, not its seed
  or salt, so the rows line up across campaigns. A row is judged on its pairs: in each round the
  two candidates built one after the other, under whatever load the machine had then, so the
  table gives Shikumi's wall minus Cargo's for every round, with the median and range of those
  differences. Each row in a copy of its own is set beside its control: both rows' Shikumi
  median and worst round, and Cargo's worst. A row whose Shikumi rounds spread wider than Cargo's
  in the same rounds is named, to be broken down by its parts rather than averaged. A table of
  the machine through each round follows, over both candidates' builds in it: the outside cores,
  the machine's CPU less the job's over the builds against their walls, so the job's own cgroup
  and the daemon's are left out; the least memory available and swap free as a build started;
  and the pages swapped and the time every task fully stalled on memory and on I/O across them.
  A row meets
  when that median is below zero and ties when it's zero. It fails when
  it's above zero, when Shikumi's median is above the last campaign's, or when a Shikumi build
  waited for something its trace didn't say: a step past its reasons by more than 5 ms once its
  runtime thread's wait for a CPU is taken off, judged whole where no wait was recorded. The table
  names the steps, and gives per row the CPU wait on a line of its own and how many steps the
  bound alone counts. None of those has a
  margin: a spread of differences is answered with more rounds. Each row also sets the floor
  beside both wall times: rustc's and the linker's own runs along its median round's critical
  path, which each Shikumi record carries from its trace, and beside it the builder's share of
  the compile and link steps on that path. The rest of the path is broken down by what it was
  spent on, a wait for a full resource by what its holders were doing over it, its holders being
  units and the steps a queue names as holding it, and any of it that
  isn't the compiler, the linker or a full resource is named as a finding. Cargo's records carry
  no critical path, since Cargo writes no per-unit timing unless it's asked to, which changes the
  command the bar times. With `--cargo-paths`, each timed round builds Cargo's side again, untimed
  and with `--timings`, in a copy of its own that follows the timed one's, and appends Cargo's
  critical path for each build in a published schema at version 5.0: rustc's runs, waits for a job
  slot while every job ran a rustc, and what Cargo's report doesn't name, to its 10 ms resolution,
  beside the timed walls and never in them. A row whose path crosses a compile that didn't say when its compiler ran isn't
  measured. Each Shikumi build a run timed has rows of its own, named by its package's and
  toolchain's store hashes, each paired with the Cargo build of the same round and never with the
  other Shikumi build's; the two are set against each other only in a table of their own, their
  difference in each round both built, each on its own salted copy of the one workload, which
  judges neither.
- **Late steps broken down.** `shikumi-bench bar late` reads a job's `--records` and the traces it
  kept, and splits every step past the late bound of every Shikumi build, marked where its wait
  for a CPU keeps it from being late, by
  what the build's runtime thread was doing over it. Each part comes from a record that covers it:
  running, named by what the thread's cpu-clock samples in the stretch ran, when per-thread
  captures of them are given with `--cpu`, each sample naming the time nearer it than its
  neighbours and each part counting its samples, and a stretch with none saying so; without them,
  by the innermost frame of Shikumi's own crates on the thread's stack at the switch-out that
  ended it, or, on a stack with none, by how many user frames it was unwound to and the outermost
  of them; off its CPU, by that switch-out's kernel chain and, where the thread's own capture has its
  stack, the two innermost user frames it blocked in and the Shikumi frame that called them, with,
  for a futex wait, the other threads of its process seen in the allocator meanwhile when a
  per-process capture of it is given with `--threads`; parked, in epoll's wait or between a park and an
  unpark line of the trace, named by the wake that ended it and, for a pool's job, the file and line
  that started it, by the path of each lock a lock wait line of the trace says was waited for over
  it; and not observed, naming the record that wasn't there. What no record covers is the
  remainder, on its own line and never in a part. A thread Shikumi starts names itself by where it
  did, and a park its wake ended is named by that site. A park a wake from a blocking-pool job or
  a thread ended that no wake site, lock wait or kernel chain names is a remainder of its own, on a
  line of its own.
  The switch records are a system-wide capture of context switches with kernel chains,
  `--switches`, and the stacks are per-thread captures, `--stacks`, both on the monotonic clock.
  The system-wide capture is read by the bench itself on every core, within the late steps'
  windows and further around any step whose runtime thread's switches don't reach its start or end,
  up to the ends of the step's build. Its kernel frames are named from this boot's
  `/proc/kallsyms`, so a capture from another boot is refused. The stacks are read through
  `perf script` from `--perf`, and how many bytes of the user stack each capture copies is
  printed, since no stack is unwound past that copy. A capture that can't be read is not observed,
  naming why. With `--wakes`, a system-wide capture of `sched:sched_waking` with kernel chains, a
  stretch off its CPU is named by the wakeup that ended it, its waker's task and kernel path, and
  from the wakeup to the switch-in is a part of its own, runnable and waiting for its CPU; a build
  the capture covers whose stretch has no wakeup of it says so. Recording it needs read access to
  the kernel's tracing directory, `/sys/kernel/tracing`. It prints one table, by row and candidate
  and then by kind of step, then every step past the bound with its parts and its split by the
  runtime thread's scheduler counters into on its CPU, waiting for a CPU and parked, with a
  remainder line, or why it isn't split, then, per build, each wait for
  admission on its critical path with the time a build slot sat free over it and the longest such
  stretch, and on stderr how long its reads took.
- **A thread's whole window broken down.** `shikumi-bench bar thread --capture <file>` reads a
  per-thread perf capture recorded with `--switch-events` and kernel chains on its context-switch
  samples, through `perf script` from `--perf`, and breaks down each thread it followed, or each
  `--tid`, over its window: from its first record to its last, or from `--from-ns` to `--to-ns` on
  the capture's clock. The parts are on its CPU, waiting for a CPU after a switch-out that left it
  runnable, and off its CPU by the kernel chain of its last context-switch sample before the
  switch-out, past the scheduler's frames and cut to `--frames` of them, with a part of its own for a
  switch-out no sample came before. Each part counts its stretches. Time before a thread's first
  record, past its last, and from a lost record to the thread's next is the remainder. A capture
  whose switch records perf printed a different number of than the file holds, or that holds none,
  is refused. It reads any thread a capture followed, the bench's own included, with no trace.
- **What a build kept off the store.** `shikumi-bench bar structure` reads a job's `--records` and
  the traces it kept, and checks each Shikumi build: it sent no unit output's bytes to the store,
  added, held or rooted no output any build of the job handed Shikumi's cache, the untimed builds
  that led to it included, and placed no executable by copy where the memory root's filesystem
  runs programs. A short-memory row's build also worked on disk as it started short of the
  reserve, which its build line's `short` says of its run directories and the copies it handed
  alike, with every unit it ran a tool for seeded from its session, and its record says its
  sessions were in memory, by their link and by the memory root's record, as it returned and once
  its owner was done. An edit-beside-owner-copy row's build started while an owner of its worktree
  was at work, as its record says. It prints each check's builds held, broken and not observed,
  names every broken one, and fails when one is. Beside the checks it prints, for each build
  untimed builds came before, whether an owner was at work as it started; and each build's owners'
  landing: the snapshot bytes and output bytes their line says they copied, and
  the snapshot publishes from their spans, over their window from the first's start to the last's
  end and summed.
- **Tool time by how units ran.** `shikumi-bench bar units` reads a job's `--records` and the
  traces it kept, and sums each Shikumi build's units' tool intervals by how they ran: by
  derivation, or in the owned sandbox fused with their pair or apart, seeded from a session or not.
  Per row and candidate it prints the builds' memory words, then for each way a unit ran how many
  builds ran one that way, its units and its tool seconds a build, median and range, and how many
  of those units carried no tool interval. A tool interval that ends before it starts fails the
  read, naming its unit.
- **A capture's records counted.** `shikumi-bench perf-stats <file>...` counts each perf.data
  file's records by type on every core and writes, beside each as `<file>.stats.txt`, the totals
  `perf report --stats` prints, which perf counts on one thread. A file it can't count gets its
  error there instead, and one of compressed records is refused, since the events inside them
  aren't counted.
- **Operation counts.** After its timed rounds a bar runs `--counted-rounds` more, one by default,
  whose builds of every candidate run under a seccomp listener that counts the syncs, creates,
  unlinks, renames, mkdirs, rmdirs, mounts, unmounts and connects their process trees make, the
  ingest owner's included, by the program that made each. A counted build is slowed by its
  counting, so a counted round writes one line per build to `--counts`, in a published schema at
  version 1.2, and no record. `verdict --counts` sets each Shikumi build's counts beside Cargo's,
  as the
  counted rounds' median and per crate the scenario builds. Counting needs Linux 5.8 or later.
- **What a run measures.** `--checkout` names the checkout a bar, a cold run or a comparison
  measures. The bench builds its flake's `shikumi` and `rust-toolchain` packages, refuses a
  `--shikumi` or `--toolchain` that isn't one of them, naming both, and writes them, the
  toolchain's builder and the digest of the checkout's diff into every record and count.
- **Placed directories, a diagnostic.** `bar --place <directory>=<place>` moves one of Shikumi's
  own directories for every round, `run-directories` (with the cache's front tier),
  `sessions` or `state`, to a directory under the place given, such as a tmpfs, by a link made
  before the round's first build and removed at its end. The bench checks the state database's
  write-ahead log and shared memory land in the place. Every record and count names the
  placement, and `verdict` shows a placed run's rows only as diagnostics, with what their numbers
  would give; no campaign places anything.
- **One crate's rustc, compared.** `shikumi-bench compare-rustc` builds a generated workspace cold
  with Cargo and with `shikumi build`, makes a scenario's edit in both, and sets the named crate's
  rustc, and the builder that starts it, side by side: every argument, variable and working
  directory that differs, and every file each created, renamed or removed, by directory, with
  every link followed and the mount the directory is on.
- **The engine's overhead.** `shikumi-bench overhead` builds the overhead fixture through the engine
  with either executor, every unit new to the store, and appends a record per build whose buckets
  come from the build's own trace, which `--traces` also writes out. With `--again` it builds the
  fixture once untimed and syncs the disk, so the first build's writeback isn't timed, then times
  a second command over the same state, unchanged or with one leaf edited, and writes that
  command's trace, from which the hold's share of a no-op or an edit is read. An edit runs the
  leaf and the units that take its output, whose identical outputs cut it off there, and the
  command stops if the second build runs anything else.
- **The store's own operations.** `shikumi-bench store populate` fills a store to a size, and
  `store gc` measures the daemon's collection while a worktree's root generations keep part of a
  fresh unit set, one record per collection. `store delete` frees the same store by one
  `nix store delete --skip-live` naming what the worktree stopped rooting, still-rooted units among
  them, and checks that the delete took nothing else; `--one-path` times one call naming a single
  path nothing refers to. All three change the store for good, so they refuse to run on a machine
  whose store isn't declared disposable. The flake's `measure-gc-*` packages are NixOS VMs, one per
  implementation and store layout (the image with an overlay, the same with auto-optimise-store,
  and a plain ext4 store), that declare theirs; they're never part of the gate.
- **A run's CPU by step.** `shikumi-bench cores record --out <file> -- <command>` runs a command,
  such as the gate's `nix run .#gate -- --log-format internal-json`, a measured job or a reading,
  and every 100 ms samples each CPU's run time from `/proc/schedstat` beside its tick-sampled busy
  from `/proc/stat`, every process's CPU time and cgroup, the exact `usage_usec` of the cgroup v2
  the command runs in, of every step cgroup under it, and of every Nix daemon connection's unit
  under `system-nix\x2ddaemon.slice`, with the build starts and stops Nix reports and the step marks
  any process writes on the command's stderr. Every other line of the command's stderr goes in the
  record as it came, with when it came, so Nix's internal-json activities, such as a copy into the
  store, keep their times. A job runs in a cgroup of its own, as the run queue's scopes and
  `systemd-run --user --scope` give it. Nix's messages and build log lines still reach the
  terminal. A host without the run time, the command's cgroup or the daemon's slice is named
  in the record and on stderr. Each sample also carries `/proc/vmstat`'s compaction counters, the
  machine's I/O stall from `/proc/pressure/io`, and each listed process's block-layer reads and
  writes from its `/proc/<pid>/io`, which `cores read` sums by where each process ran and by its
  name. The record is JSON lines in a published schema at version 2.5, which reads records at 2.0
  to 2.4 too, and the recorder prints its own CPU over the run.
  `cores mark <start|end> <name>` writes a step mark for a script. The bar marks its setup, open
  and close, each round and each step of a round: its write, preparation, edits, flushes, builds,
  check, reference builds, records and clean, with a reference copy inside the edit that needs
  one, and the clean's move aside, tree removal, memory sweep and store delete, whose check, start,
  names and wait for the daemon are marked in turn, the wait split by the daemon's own log into its
  lock, its roots, the paths it deletes and its sweep of `.links`. Each flush's start mark carries the `Dirty` and `Writeback` bytes
  `/proc/meminfo` gave just before its sync. Inside each build it marks the parts in
  turn, each ending as the next starts: the lead edit and lead build, the timed edit, the timed
  build, the owner wait, the trace and outputs read, Cargo's check, the record, Cargo's timings and
  what's kept.
- **Counted steps.** `cores step <name> -- <command>` runs a command as a job step in a cgroup of
  its own, made under the job's cgroup, which the recorder names to its command in
  `SHIKUMI_CORES_JOB_CGROUP`. The step's process moves itself in, so everything the command starts
  is counted there however short-lived. At the end it moves itself and anything left running back
  to the job's cgroup, reads the emptied cgroup's CPU, writes that read in its end mark, and only
  then removes the cgroup. The bar counts each timed build this way, Cargo's and each Shikumi
  build's, named by round, scenario and candidate. A step that can't have a cgroup of its own runs
  uncounted, and its mark names why: no job cgroup, a job cgroup that's the root, a process
  already outside the job's cgroup itself (inside another step's, say), a read-only cgroup
  filesystem, permission denied, a refused move, or a cgroup that couldn't be emptied or read at
  the end. Outside `cores record` a step just runs its command, saying so on one line. Either way
  it exits as the command did.
- **Reading a run's CPU.** `cores read <file>` first prints the time rule's split: the job's wall
  as timed builds, owner waits, lead builds and everything else. An owner wait, the wait after a
  timed Shikumi build for its ingest owner, is Shikumi's own work that a user waits for, and a lead
  build, cold or warm, is part of what its row measures, so both count with the timed builds.
  `cores check <file>` prints the split and fails when everything else is more than the timed
  builds, owner waits and lead builds together. Then `cores read` sets exact totals beside sampled rows, each total
  ending in a remainder of its own. The job's cgroup holds the command's process tree, counting
  only its processes listed inside the cgroup and outside every step's, the recorder, the
  cgroup's other processes, a row per counted step holding its cgroup's final read exactly, and
  the cgroup's CPU none of those accounts for. A step whose final read never came keeps its last
  sampled read, and the reading says so; each uncounted step is named with its reason. Beside it, the daemon connections a process of
  the command's tree opened, matched by the client pid in each unit's name, hold the builds, build
  processes no build claims, and a signed remainder; a connection that closed between two reads
  keeps its last read, and the reading says how many did and over how much wall. Then come the
  daemon's other connections, the command's processes moved out of its cgroup, other processes on
  the machine, and the machine's remainder, which add up to the machine's run time exactly, in
  nanoseconds. The tick-sampled busy is a line beside it, outside the sum, since it misses time
  tasks moving between CPUs spend running, and it's the machine's figure only for a record without
  run time, which says so. It gives each row's wall, CPU time and cores busy, then cores busy over
  time per step in `--bucket-ms` buckets, then the marked steps, nested and outside the sum, each
  with its wall, the command's CPU and the machine's inside it. A build claims the build user
  whose span of live processes starts near the build's start and ends within two samples of its
  stop, so builds that start together are told apart by when each ends. A build with two such
  spans or none, or a span two builds could claim, is a tie, and the tie's CPU stays on its own
  line. The reading ends with each marked step's growth in the compaction counters and kcompactd's
  CPU over it, leaving out steps with none. Then come the flushes, each with its wall beside the
  dirty and writeback MiB it started with, summed by the step around them and over every flush,
  with unread readings counted and named.
- **Self-checking records.** A record doesn't parse unless its buckets cover every step its
  mechanism pays in its scenario, inside its timer, and its outcome matches the fixture's model.
  `validate` also regenerates each fixture from its seed and parameters and refuses a digest that
  doesn't match.

The record's schema, the cores record's and the overhead fixture's unit graph schema are tracked
in `bench/schema/`.
[Contributing](../contributing.md#the-benchmark-harness) has the commands.

## Out of scope

| Excluded | Why |
| --- | --- |
| Shipping a patched compiler | Shikumi works on unmodified toolchains, using their internals only from outside |
| Reimplementing the Nix evaluator | the host's evaluator is the only one that reads a repository's Nix |
| Content-addressed derivations, dynamic derivations, recursive Nix, import-from-derivation | not shared by all three Nix implementations |
| Native Windows | Windows runs Shikumi inside WSL 2, as Linux |
| Repository-specific tools: doc tools, docs layouts, scratch policies, licence-header rules, leases | they're declarations a repository makes |
| Depending on an external run queue | a lease, if Shikumi needs one, is its own concept |
