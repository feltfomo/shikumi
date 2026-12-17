# Declarations

A repository lists its projects in one manifest, and each project declares itself in one file of
plain records. Shikumi checks every declaration in one pass and reports every finding at the user's
own code, so one mistake never hides the rest. [The declarations
reference](../reference/declarations.md) lists every field, type and finding code.

How it works: [the declaration layer](../architecture/declarations.md).

| Capability | Status |
| --- | --- |
| One manifest, one declaration file per project | Current |
| Plain records through the `shikumi.project` factory | Current |
| Schema with required fields, closed enumerations, typed paths and globs | Current |
| Checking in one pass, each finding with a code, path and source position | Current |
| Findings rendered against the user's file, or as JSON | Current |
| Evaluation failures as findings at the user's code, by kind | Current |
| Each project evaluated on its own, so one failure leaves the rest checked | Current |
| A failure only inside Shikumi's own Nix reported as a Shikumi bug | Current |
| Extension namespace with the repository's own schema | Current |
| Module adapter for NixOS and Home Manager | Current |
| Module adapter for flake-parts | Current; unverified against flake-parts itself |
| Global and focused compositions | Current |
| The remainder as a scope | Current |
| The remainder's own format, lint and checks | Accepted target |
| Refusal at build, shell, verb, hook, service and query | Accepted target |
| Typed parameters, sensitive inputs, confirmation, timeout, locks | Accepted target |
| A generated command CLI with listing, planning and completions | Accepted target |

Every evaluation reads only the repository's keyed files, as [the context cache](context-cache.md)
says.

## The manifest and declaration files

The manifest is `shikumi.nix` at the repository's root, and each project's declaration is
`project.nix` in its directory. Nothing is discovered by scanning, so joining is a reviewed change
to the manifest. A declaration file returns `shikumi.project` applied to a plain record, and it's
called with whichever of `shikumi` and nixpkgs' `lib` it names.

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

People author declarations in Nix, and the real Nix evaluator runs them. `shikumi.lib` takes the
nixpkgs source tree from whoever imports it, runs on its `lib` and reads its package set for the
catalog. The `shikumi` command evaluates with the nixpkgs the repository's [lock](lock.md) pins.

## Plain records

A declaration is a flat set of small records: `project`, `packages`, `env`, `toolchains`, `steps`,
`commands`, `services` and `extensions`, with a step's `after` as the one ordering edge. What a
project writes is what Shikumi reads, with no merge order and no priorities.

A large declaration splits across files with plain `import` and `//`, and a condition is
`lib.optionalAttrs` or a list of entries. Composition across projects is the manifest.

## Schema

The schema is generated from the vocabulary the checker checks with. A required field with no value
is a finding, never an empty default, enumerations are closed, and paths and globs can't leave the
repository. Text the document carries can't refer to a store path or contain the repository's
location.

## Checking in one pass

Shikumi's checker, in Rust, checks every composed project at once, against the declaration record
and the repository's extension schemas. It returns every finding, each with a stable code, the
field's path and its source position. Across projects it holds that:

- a dependency names a listed project;
- a step runs after a step of its own project;
- neither dependencies nor steps loop;
- a command, service or toolchain name has one owner;
- every toolchain import names a toolchain its project defines;
- every package picked is in the catalog;
- no shell gets one variable twice or two packages under one name;
- every listed directory has a declaration, and no listed directory lies inside another.

## Source positions

Every attribute keeps the file, line and column that defined it, through `import` and `//` too,
relative to the repository root. Some values have no position of their own, and each of those is
located at the nearest enclosing field that has one:

- a list element;
- an attribute that `builtins.mapAttrs` built;
- an attribute whose position lies outside the repository, such as one nixpkgs' `genAttrs` built.

## Readable findings

`shikumi registry check` renders the findings against the user's own files, the way rustc does, or
prints the document that carries them with `--format json`. Shikumi's Nix never throws on a
declaration that Nix can still represent. A value of the wrong kind, such as a function or a path
where text belongs, comes back as a finding.

```text
error[unknown-reference]: `project.dependsOn[1]` names `nowhere`, which isn't a listed project
 --> projects/dangling/project.nix:6:5
  |
6 |     dependsOn = [
  |     ^^^^^^^^^
  = help: list `nowhere` in the manifest, or take it out of `dependsOn`
```

## Diagnostics as data

The registry document carries the findings. One that carries any has no projects, and every consumer
refuses it, naming every finding. The producer and the viewer share one refusal, and the table's
refusal row lists the entry points that are targets.

## Evaluation failures

A declaration that Nix can't evaluate comes back as that project's finding, naming the kind. The
kinds are a declaration that doesn't parse, uses a variable nothing defines, calls something that
isn't a function, throws, fails an assertion or holds text that isn't valid UTF-8.

The finding sits at the innermost place in the user's own files the evaluator's trace passed
through, or at the project's file where the evaluator gives none. It lists the user's other places
on the way as notes, and leaves out Shikumi's own frames and nixpkgs'. Text that isn't valid UTF-8
is located to its field.

```text
error[thrown]: evaluation threw an error: summary is required
 --> projects/thrown/helpers.nix:2:49
  |
2 |   required = name: value: if value == null then throw "${name} is required" else value;
  |                                                 ^^^^^
note: reached from here
 --> projects/thrown/project.nix:7:15
```

| When the failure is | Shikumi reports |
| --- | --- |
| of a kind Shikumi doesn't recognize | the evaluator's own message |
| framed only in Shikumi's Nix | a bug in Shikumi, with those frames for the report |
| in the manifest | that one finding, since every project's directory is the manifest's to say |

Each project is evaluated on its own terms, so every other project is still checked in the same
run, its findings beside the failure. A focused composition gives each of its projects what the
global one gives. The kind, the location and the user's frames are the same on CppNix, Determinate
Nix and Lix; the evaluator's own wording isn't.

## Extension namespace

A repository declares a schema per namespace in its manifest, written in `shikumi.lib.types`, and
projects put metadata under `extensions.<namespace>`. Shikumi checks it against that schema and
passes it to the document unchanged. A namespace without a schema is refused, and so is a schema
built from anything but the public vocabulary.

## The module adapter

`shikumi.lib.modules` has a module each for NixOS, Home Manager and flake-parts whose
`shikumi.projects.<name>` option takes a `shikumi.project` result and gives back the same value. It
has no merging and no schema of its own, and flake-parts gets the option at the top level and per
system.

The NixOS and Home Manager modules are tested in those module systems. The flake-parts module is
tested against a copy of flake-parts' own option declarations, not flake-parts itself, so it's
unverified there.

## Compositions and the remainder

The global composition holds every project plus the remainder. A focused composition holds one
project, every project it depends on and every project whose toolchain it imports, transitively, and
never reads any other declaration. Both read the whole catalog.

The remainder is the scope of every source outside the listed directories.
