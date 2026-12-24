# Rust sources

Each Rust package is one source, addressed as a store path: a registry crate fetched by its
checksum, and any other package read from disk with exactly what its units may read. A unit is
reused for the files it read rather than for its whole source, and the owned sandbox reads an edited
source from a tree on disk rather than sending it to the store. It's current, in `shikumi-rust`.

What it gives you: [Rust sources](../capabilities/rust-sources.md).

## Sources

A crates.io crate is a fixed-output derivation that downloads its `.crate` by its checksum, unpacked
by a unit that runs GNU tar under the builder's `wait`, which holds the builder's output open until
tar has exited. In the owned sandbox the download and its unpacking stay in [Shikumi's
cache](cache.md); in a build of derivations both are the daemon's.

Any other package is read from disk and added by content, laid out from the workspace's root. So a
test's `CARGO_MANIFEST_DIR/../..` lands where it does in the checkout, and a checkout's location
never reaches a unit.

Its source holds what its units may read and nothing else Git doesn't track: the package's files Git
tracks, less `target`, hidden entries and nested packages, and every existing file one of its Rust
sources names, wherever it is. A scan of each source finds those, followed from the package's crate
roots the way rustc reads them.

- A module declared without a body is looked for where rustc's rules put it from the file that
  declares it, read the way rustc reached that file. A crate root, a `mod.rs` or a `#[path]` file
  has its modules beside it, and any other `foo.rs` under `foo/` (rustc 1.99.0 and 1.100.0
  `rustc_expand/src/module.rs`).
- An `include!`, `include_str!` or `include_bytes!` of a literal path or of
  `concat!(env!("CARGO_MANIFEST_DIR"), ...)` names its file.
- The scan ignores `#[cfg]`, so it can name a module rustc skips, and keeps only files that exist. A
  file rustc can't reach, such as a scratch file beside a module's real place, stays out unless Git
  tracks it.
- A tracked symlink whose target is a path inside the workspace that its listing holds brings what
  the listing holds there, less hidden entries, at the link's place. Each file is keyed by its
  contents and read from where it's tracked, so the source key, its kept tree and its store copy
  agree. A build script or an include that looks through the link finds the files as a checkout
  does.
- Any other symlink, one out of the workspace or to files the listing doesn't hold, is held as
  itself, so a tracked link to a secret outside the package never brings the secret. A source that
  reads through such a link, the link itself or a file under it, is refused naming the link, since
  its store copy couldn't hold what it read. Links that lead back into themselves are refused
  naming each link.

A package Git doesn't know holds every file in its directory, under the same rule for what a package
leaves out. That's one outside every repository, and one in a repository whose index holds none of
its files, whether it's ignored there or not added yet, read from the index alone so no machine's
exclude settings change it. Git failing for any other reason inside a repository, a checkout it
won't read for its owner or a corrupt index, stops the plan with Git's message rather than listing
the directory.

## What a unit is built from

One source per package is cheaper to hash, add and bind than one per unit, but it holds more than
any one unit reads, so a unit is reused for what it read rather than for its whole source. The
builder writes, into a compile's output, the source files rustc's dep-info says it read, by
whichever path rustc opened them: through the link, through the store path `CARGO_MANIFEST_DIR`
names, or with `..` in either.

A compile that read something its source can't name depends on more than its files, so it records no
reads and is found only by its own action. That's a file outside the store, or the source's own path
through a variable whose value names it, as `env!("CARGO_MANIFEST_DIR")` does. The backend gives the
engine a [source-reads key](cutoff.md#the-source-reads-index) for each compile and build script run:
everything its action names except the source.

A README or `tests/` edit moves the source and every unit's action, and the library is found again
by its reads. The integration test, whose reads include the edited file, builds, as under Cargo. A
file a proc macro reads with plain file access isn't in dep-info, so, as under Cargo, a change to it
alone doesn't rebuild the unit.

A unit whose output names its source's store path, such as a test that builds in
`CARGO_MANIFEST_DIR` to read its package's files when it runs, holds the whole source. It's built
again for any change to it, so what it finds at run time is the source as it is.

## Hashing sources

A source's files are hashed, and Rust sources scanned, only when their stat changes, through the
[stat cache](context-cache.md#cheap-hits) in `.shikumi/sources/` under the workspace's root. A
source's NAR hash is kept by the digests of its files, so an unchanged source costs a stat per file.
Every file streams from disk through a buffer, into its digest and the NAR's hash.

## Source trees

A build that may run in the owned sandbox keeps each source read from disk as a tree under
`.shikumi/sources/trees/`, in a directory of its package's own. A tree is a directory named for its
store path and laid out as its NAR, whose files are hard links into `.shikumi/sources/files/`, one
per digest, beside a list of the files it links.

A tree is made in its NAR's order, depth first and each directory's entries by name, as Nix unpacks
a store path. So where the workspace lists a directory in the order its entries were made, as btrfs
does, a tree lists as its store path does.

A file goes there once, copied from the checkout and held to the digest its source was keyed by as
it's copied, so one that changed since, or that's turned into anything but a file, is refused. A
file takes its digest's name only once it's whole, and a tree its store path's once it's made, so a
build that dies, or a tree that fails part way, leaves only temporaries. A temporary takes a name
nothing else holds, since another process can hold the one this process would take.

Nothing is synced: the trees are rebuilt from the checkout, so they're made crash-safe by the boot
they were made in, which the trees' directory records. The first build of another boot, the one time
a file renamed into place can come back short, discards every tree and stored file under the trees'
lock alone and makes them again.

A tree is never written again, and its files are read-only. Its directories stay writable by their
owner, as a checkout's are, so `rm -r` or `git worktree remove` removes the trees with their
worktree. An edit's tree costs a link per file and the bytes of the files it changed.

### Which units see a tree

The owned sandbox shows a unit the tree in its source's place, so an edit sends the store nothing
before its first compile.

A build script's run, and a compile that loads a proc macro, run the package's own code over its
source, which may list it. A tree and its store path are two directories, and how each lists turns
on its filesystem as well as the order its entries were made in. So every unit of such a package
reads a copy of the source whose directories list in name order, at the source's store path, under
either executor. [The sandbox](sandbox.md#sorted-copies) says how a copy is made, and what a unit
reads where one can't be.

rustc itself lists no source directory, since it opens only the files a module tree and an
`include!` name, so every other package's units read the source as it is.

### What still reaches the store

An output can name its source, as a test that reads its package at run time does, and a program run
right after the build reads it in the store. So once its compilers are done, a build in the owned
sandbox adds each source its outputs name that the store lacks, in one request before it returns.

No other executor reads a tree. A build that asks for derivations, or runs where the owned sandbox
doesn't exist, keeps none and adds every source the store lacks before its units run; one that asks
for the owned sandbox and falls back has made its trees for nothing. Confirming an output reads its
sources from the store, so the engine refuses a confirmation whose sources the store has lost since,
naming them; the push path's derivation builds add them.

### Removing trees

Each of a plan's inputs holds the trees' lock shared for as long as it lives. A build that can take
the lock alone removes, once its own trees are made, every other tree of the packages it built, the
trees of every package outside the workspace's metadata, and the files only those trees linked, read
from their lists. So a build of one selection keeps another's trees, and a build that removed
nothing lists no file. Where a list can't say what its tree linked, because temporaries were left,
or a list is missing or names anything but a stored file, that build removes every stored file no
tree links.

rust-project.json gives a package read from disk its directory on disk, since its source needn't be
in the store.
