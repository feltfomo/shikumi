# Rust sources

Each Rust package's source holds the files Git tracks and any file its code names, so an untracked
file never reaches the store and a new one is built before Git knows it. A unit is rebuilt only for
the files it read, and an edit to a source reaches the store only when something needs it there.

How it works: [Rust sources](../architecture/rust-sources.md).

| Capability | Status |
| --- | --- |
| A package's source: the files Git tracks, and any file its sources name | Current |
| A compile built again only when a file it read changes | Current, Linux |
| A source's files hashed only when their stat changes | Current |
| An edit sends none of its package's source unless an output names it or its own code may list it | Current, Linux |

## The source

A path package's source holds its files Git tracks, less `target`, hidden entries and nested
packages. It also holds every existing file rustc can reach from the package's crate roots:

- a module declared without a body, where rustc looks for it from the file that declares it,
  `#[path]` ones included;
- an `include!`, `include_str!` or `include_bytes!` of a literal path or of
  `concat!(env!("CARGO_MANIFEST_DIR"), ...)`.

So an untracked editor backup, credential or scratch file beside a module's real place never reaches
the store, and a new module, included file or crate root is built before Git knows it.

| A file | Reaches the compile |
| --- | --- |
| a module declared in a file only an `include!` pulls in | once Git tracks it |
| a file only a macro or a proc macro names | once Git tracks it; before then the compile fails naming the file |
| a tracked symlink to a path Git tracks inside the workspace | as what Git tracks there, at the link's place, as a checkout shows it |
| any other symlink, out of the workspace or to files Git doesn't track | as itself, never with what it points at; a module or include that reads through it is refused naming the link |
| symlinks that lead back into themselves | never: the build is refused naming each link |

A package outside a Git repository holds every file in its directory, less the same entries. Git
failing inside a repository for any other reason stops the build with Git's message.

## The build date

Every build script runs with `SOURCE_DATE_EPOCH` at one constant, 315532800 seconds after the Unix
epoch, the earliest time a ZIP archive can hold, `shikumi_action::builder::BUILD_TIME`, and so does
every compile it starts. A C compiler's
`__DATE__` and `__TIME__` give that date on every build, so a script that compiles C, as
libmimalloc-sys's does, gives the same bytes each time. That's the one difference from Cargo a
program sees: its embedded build date is the constant, not the wall clock. A script that reads the
system clock itself still sees the wall clock, and its unit is marked as not reproducible.

## What a build script sees

A build script runs in its package's source, as [the source](#the-source) has it, with the
variables Cargo gives a script and its dependencies' outputs. Nothing of the repository around the
package reaches it: not a sibling directory, and not the repository's `.git` or `.jj`. A script that
stamps a version from the commit it was built at, as jj's `cli/build.rs` does from `../.git/HEAD`,
finds nothing there and gives its version without the stamp, where Cargo, building in the checkout,
gives it with one.

A project that wants the stamp reads a variable first, as jj's script reads `NIX_JJ_GIT_HASH` before
it looks for a repository. A project's declared variables don't reach a unit's build yet, so that
route waits on them; see [variables](rust-backend.md#variables).

## Rebuilt for what it read

A README or a file under `tests/` is in the package's source, and an edit to one rebuilds only the
units that read it, as Cargo does. An integration test reads its own file, and a library its modules
and includes. A unit is found again by what rustc's dep-info says it read, by whichever path rustc
opened it.

Some units are built again for any change to the source, so they read the source as it is: one whose
output names its source's store path, as a test that builds in `CARGO_MANIFEST_DIR` to read its files
at run time does, and one whose code reads `CARGO_MANIFEST_DIR` itself through `env!`.

A library's metadata and codegen are found this way only together, so nothing ever compiles against
one crate hash and links against another. Whatever a build runs on a unit found this way is asserted,
local only, until it's built from the unit's own action.

## macOS

A compile there doesn't say what it read, so any change to its package's source builds it again.

## Sources on disk and in the store

In the owned sandbox, a unit reads a source an edit changed from a tree on disk, made in its NAR's
order, unless its package's own code may list the source.

| A package | Its units read the source | An edit to it |
| --- | --- | --- |
| with no build script, and no compile that loads a proc macro | from its tree on disk | sends the store nothing |
| that runs a build script, or a compile of it that loads a proc macro | at its store path, since that code may list the source | is sent to the store |

Either way a program that reads its package at run time, right after a build, finds the package's
source in the store, whichever executor built it. Confirming an output whose sources the store has
lost fails, naming them.

## Hashing

An unchanged source costs a stat per file, and nothing is ever whole in memory while it's hashed, as
[hashing sources](../architecture/rust-sources.md#hashing-sources) says, under the stat cache's
[racily clean rule](../architecture/context-cache.md#cheap-hits).
