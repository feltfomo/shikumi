# The context cache

Every evaluation of a repository's declarations runs in pure mode from a copy of exactly the files
it may read, so it can't build, run a program or read anything that ties it to the machine. What it
came to is cached, so producing the document again reads nothing but a stat of each of those files.

How it works: [the context cache](../architecture/context-cache.md).

| Capability | Status |
| --- | --- |
| Pure evaluation from the keyed files alone, its result cached | Current |
| No builds or reads of build outputs while evaluating | Current |
| Nothing read outside the keyed files, the layer and the locked nixpkgs | Current |
| A value built from a prefix of the cache directory both copies share, on Lix | Limited, waits on Lix evaluating a `local?root=` store at its logical store path |

## The keyed files

An evaluation reads a store copy of the manifest, and the `.nix` files Git tracks inside a listed
project's directory or the catalog's. A declaration that imports or reads anything else is refused,
naming the file:

```text
error[not-keyed]: `app/untracked.nix` is read here, and evaluation may read only the repository's keyed files
 --> app/project.nix:5:15
  |
5 |     summary = import ./untracked.nix;
  |               ^^^^^^
  = help: keep what a declaration reads in a `.nix` file Git tracks, inside a listed project's or the catalog's directory, and not behind a symlink
```

A declaration can't read a file Git doesn't track, `.git`, a file outside the repository, a file
behind a symlink, a file that isn't `.nix`, the clock, the host's system or the search path. A read
that would tie the declarations to the machine or the moment, of a file outside the repository, the
clock, the host's system, a search-path lookup such as `<nixpkgs>` or a URL, is an `impure` finding.

A directory listing of the repository reads the store copy, which is the same from every worktree of
a commit. Text that holds the copy's location or its name is refused as the repository's location. A
finding that quotes a store path, from an evaluator's error or a package's name, quotes it without
its hash.

## No builds

A declaration that imports, reads, hashes or tests for a build output is refused, naming the
derivation, whether or not it took the path's string context off. So is one that runs a program
through `builtins.exec`, whatever the caller's Nix configuration says.

## Only what it entered

Each evaluation sees only its own keyed copy, the layer and the locked nixpkgs. Naming another
repository's copy, or an earlier one of its own, by its NAR hash or its path is an `impure` finding
however full the store is, so a cached run and a fresh one agree.

Every file a declaration's evaluation reaches is evaluated without any builtin that reaches a
fetcher. That holds for nixpkgs too, and however the file is reached: by `import`, `scopedImport`,
the module system or `callPackage`. The builtins withheld are `getFlake`, `fetchTree`, `fetchGit`,
`fetchTarball`, `fetchurl`, `fetchMercurial` and `fetchClosure`.

A lookup-path entry that names a scheme, given to `findFile` or bound as `__nixPath` for `<...>`, is
refused the same way. The lookups nixpkgs makes itself, such as `<nix/fetchurl.nix>`, still resolve.
Reaching any of them is an `impure` finding.

## The copy's location on Lix

On Lix a declaration's `./.` and its source positions are where the copy lies under this machine's
cache directory, where CppNix and Determinate Nix give the store path. Text holding that location is
refused everywhere.

On Lix a declaration whose answer is built from where the copy lies, such as its length or a hash of
it, is a `location` finding, found by evaluating against a second copy at another location. On
CppNix and Determinate Nix such a value is the same on every machine, since the store path depends
only on the copy's content.

A value built only from a prefix both copies' locations share, part of the cache directory's own
path, is the same under both and isn't refused, so on Lix it can differ between users.

Lix upstream owns what's missing: a way to evaluate a `local?root=` store at its logical store path,
as CppNix and Determinate Nix do. The closing item is a request to Lix for that. Until then Shikumi
refuses every location value that differs between the two copies, and passes one built from their
shared prefix. This reopens when the request lands or is declined.
