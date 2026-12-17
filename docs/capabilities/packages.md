# Packages, overrides and toolchains

Every package a shell or step uses comes from one catalog, picked by name, and a package that
differs from nixpkgs' comes from one overlay whose every entry says why. A setting such as the JDK
is owned by one project and imported by name everywhere else, so two versions of one tool can't meet
on a path unnoticed.

How it works: [the catalog](../architecture/declarations.md#the-catalog) and
[toolchains and shells](../architecture/declarations.md#toolchains-and-shells), in the declaration
layer.

| Capability | Status |
| --- | --- |
| One catalog naming every package a shell or step may use, picked by name | Current |
| A package outside the catalog refused | Current |
| Two packages under one name on one path, propagated inputs included, refused | Current |
| One overlay on the pinned nixpkgs, each entry with its reason and its release | Current |
| The catalog read for every system the manifest names | Current |
| The pinned nixpkgs held in Shikumi's own lock | Current |
| One owning project per toolchain setting, imported by name | Current |
| The catalog's packages resolved to store paths for the toolchain context | Current |
| Repository tools built as derivations, so entering a shell never compiles a tool | Accepted target |

## The catalog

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

Every package a shell or step may use is named once, under the catalog's `packages`. Projects and
toolchains pick packages by that name, for their path or for a variable that points into one.

The catalog is read once for each system the manifest names, each against that system's own package
set, since a package can differ between them: nixpkgs' JDK on Apple silicon is a different build
from Linux's.

These are refused:

- a name the catalog doesn't hold, and any pick in a repository without a catalog;
- an entry whose path names no package on one of the systems, or a package that throws as it's
  read, as an alias nixpkgs has removed does, at the entry, naming the system;
- a system nixpkgs doesn't know, at the manifest;
- a command line that names a store path, since it would run a package the catalog doesn't hold: a
  command runs what its shell's packages put on the path. A catalog that fails to evaluate is its
  own finding, and nothing is checked against it, so it doesn't turn into every project's finding.

## Conflicts

A shell's path holds the packages its sources pick, and everything those packages propagate. The
global composition's shell holds every project and every toolchain. A focused one holds its project,
the toolchains that project defines and those it imports.

Two different packages on one path under one name are refused. The finding names both packages, both
catalog entries, the propagated input that brought one of them there, the system, and both files
that put them there. That's the check that catches a JDK 21 against a JDK 25, whichever of them
arrives through another package's propagated inputs.

| Term | Means |
| --- | --- |
| different | their `name`, the `pname` and version nixpkgs writes, differs |
| under one name | one's `pname` or `meta.mainProgram`, the program it runs as, is the other's `pname` or `meta.mainProgram` |

A clash between a project and a toolchain it uses is reported at the project, and a clash between
two of either at the later one in name order. Every propagation attribute is followed:
`propagatedBuildInputs`, `propagatedNativeBuildInputs`, the four `deps*Propagated` and
`propagatedUserEnvPkgs`. So a conflict is found however the shell takes its packages.

## What the conflict rule can't see

The rule reads what evaluation shows of a package, never what the package installs, since nothing
may be built while declarations are read. So it misses:

- two packages that put the same program on the path when neither names it as its `mainProgram` and
  their `pname`s differ, such as a `symlinkJoin` of a JDK under a name of its own;
- two builds that share one `name`, such as an override that keeps the version, where only the first
  one reached is followed;
- a package whose build writes extra entries into its `nix-support/propagated-*` files beyond its
  attributes.

## Overrides

The catalog's `overrides` is the one overlay on the pinned nixpkgs, an entry per attribute it
replaces or adds. Each entry has `package = final: prev: …`, as in an overlay, `reason`, why it
exists, and `release`, what lets it go. An entry missing either text is refused.

The catalog never sees a package set, so a package that differs from nixpkgs' can only come from an
entry. A catalog entry is an attribute path, with no `pkgs.extend` or `.override` to reach for. An
overlay declared anywhere else is refused as a second overlay: an `overlays` field in the catalog,
or `overrides` in a project's declaration.

## The pinned nixpkgs

The pinned nixpkgs is the one the repository's [lock](lock.md) pins. Moving it is
`shikumi lock pin nixpkgs <tarball URL>`, which fetches the tarball and writes its hash.

## Single-owner toolchain settings

A setting such as the JDK or the Rust toolchain is defined under one project's `toolchains`, with a
description, the packages it puts on the path and the variables it sets. Another project uses it
through `project.imports`, naming the toolchain and the project that defines it. So a focused
composition takes that project with it the way it takes a dependency.

A second definition of one toolchain is refused naming both files, and so is an import of a
toolchain its project doesn't define. A focused composition reads no declaration outside its
closure, so it sees a second definition only there; the global composition sees every one.

## Store paths and the toolchain context

Reading the catalog forces no package's `outPath` or `drvPath`, so it computes no store path unless
an override's own code does. The document names each package by its catalog name and attribute path.

The toolchain context resolves every catalog entry's package to its output's store path, for each
system, without building it or reading anything a build writes. It isn't part of the document. A
package nixpkgs refuses to evaluate, for its licence or a known vulnerability, has no path there.

`shikumi registry context` prints it, as the
[`toolchain-context.schema.json`](../../crates/registry/schema/toolchain-context.schema.json)
record, version 1, which is unpublished while what its readers need is settled.

## Repository tools

Repository tools are built as derivations, so entering a shell never compiles a tool.
