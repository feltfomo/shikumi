# The context cache

The producer keeps what each part of a composition evaluated to, and the toolchain context, under a
key that covers everything the evaluation could read and everything that changes how it evaluates. A
hit skips the evaluator. It's current.

What it gives you: [the context cache](../capabilities/context-cache.md).

## The evaluation reads only what the key hashed

The keyed file set derives from `layer.rs`: the manifest, every tracked file named as a declaration
or catalog file, and every tracked `.nix` file inside a listed project's directory or the catalog's.
A file Git doesn't track, a symlink and anything behind one are left out.

Each part is staged in a directory holding exactly its keyed files, as they were hashed, and a marker
file whose value is the copy's root as a path. It's then put in a private store under Shikumi's cache
directory, which holds only such copies, the layer and the locked nixpkgs.

Each evaluation opens that store under a database of its own, loaded with `nix-store --load-db` and
registering only its own copies, the layer and the locked nixpkgs, so every other path in the store
is invalid to it. The evaluator enters each copy by `builtins.path` with the NAR hash the producer
computed, which pure mode allows without reading anything else. Naming another path the store holds
is refused as it would be on an empty store.

A read of anything the copy doesn't hold is a `not-keyed` finding naming the file. A read pure mode
refuses, of a file outside the repository, the clock, the host's system, the search path or a URL,
is an `impure` finding.

## The key

The key covers:

- the evaluator's resolved program path and its size, mtime and inode, which name its
  implementation, version and build;
- every setting the producer pins, from the one table its command line is built from;
- the layer's and the locked nixpkgs' NAR hashes;
- each keyed file's path, digest and executable bit;
- the request.

The evaluator reads no configuration file: `NIX_CONF_DIR` names an empty directory and
`NIX_USER_CONF_FILES` is empty, so the command line is all it's told. The host's system can't change
a result, since pure mode takes `builtins.currentSystem` away and the manifest names every system the
catalog is read for. Neither can the checkout's location, since a declaration sees only the copy.

## Parts

| Part | Its keyed files |
| --- | --- |
| the plan | the manifest and every tracked file named as a declaration or catalog file, which is what it tests for |
| the catalog | its directory |
| the projects | the manifest and every project's and the catalog's directory |

Editing a declaration misses the plan and the projects and keeps the catalog's read, the slowest
evaluation of a run.

## Cheap hits

A stat cache per checkout keeps each keyed file's size, mtime, ctime, inode, device and mode beside its
digest, so a run rehashes only files whose stat changed. The stat cache is `shikumi-stat`'s, which the
Rust backend's sources use too.

An entry whose mtime or ctime isn't strictly older than when the run that hashed its file began is
racily clean and is hashed again. Every write after that moment either changes the stat or leaves it
in that run's tick, so an edit can't hide behind an unchanged stat, even one made between the run's
read of a file and its write of the cache. That moment stays with the entry, whichever run writes the
cache next, so a command that sees only part of the keyed set and keeps the rest never vouches for an
entry it didn't hash.

A cache is never synced, and an unclean end of the system can leave a file with the stat it had and
other bytes. So a cache vouches only in the boot that wrote it: Linux's boot id, or the time macOS
booted, is recorded with it, and a cache from another boot is read as empty.

The moment is the time a file of the run's own took when its load wrote it beside the cache. It's
never a file another run writes too, whose later write would move the moment past an edit this run
hasn't seen. That file may be on another file system than the checkout: the rule rests on both taking
their times from one clock, the kernel's, as local file systems do. A network file system that stamps
files from its server's clock can break it.

Git judges an entry against when its index was written instead, and compares whole seconds and mtime
alone unless built with `USE_NSEC` (Git 2.56.1 `read-cache.c`, `is_racy_timestamp`). So a same-size
rewrite in the tick Git read the file, with the index written a tick later, keeps a stale digest
there; it can't here.

A cache also holds the name of what derived its entries' extra values, the Rust backend's scan of a
source, and one written by another reader, or another version of it, is read as empty. A hit costs
one `git ls-files`, a stat per keyed file and a read of each part's entry. Finding the keyed files is
a lookup of each tracked `.nix` file's ancestors among the keyed directories, linear in the tracked
files and their depth.

## Where it lives

The cache is under `$XDG_CACHE_HOME/shikumi`, or `~/.cache/shikumi` when that's unset or relative, as
the output cache reads it, never in the checkout. Entries are keyed by content, so worktrees of one
commit share them. A stat cache is one per checkout, and a private store is one per evaluator, since
each implementation keeps its own store database.

| Bound | Value |
| --- | --- |
| entries | 512 MiB, least recently read first |
| stat caches | 256, least recently read first |
| a store's keyed copies | collected by a build's upkeep once more than 8 have gathered, by a miss itself past 64 |

A miss doesn't collect. The collection, and removing the dead copies of a store's twin, are work in
the user's upkeep lane, which a build's ingest owner runs after its own: a step at a time, each after
a look at the store's collection lock, stopping at the first that finds a run sharing it or waiting
for it. A miss only moves the twin's dead copies aside, one rename each. A user who never builds has
no lane, so past 64 keyed copies a miss collects the store itself and says so on stderr and in its
trace: a collection at most once per 64 copies, never unbounded growth.

On the 10,000-project fixture, a collection of 10 paths and 304.49 MiB took the collector 5.1 s and
the twin's prune 6.6 s, each on one core
([the record](../records/context-cache-collection.md)).

## How runs share the cache

A hit reads entries and waits on nothing. A miss holds the store's collection lock shared from before
its first root until every copy it needs has landed. Each copy is rooted by a link of its own in the
store's roots, but the link names a path that isn't valid until its copy lands, and a collection
skips such a root; the copying evaluation's own temporary root ends when it exits.

A collection holds that lock alone from before it reads the roots until it has deleted. So under the
hold it either ends before the roots or starts after the copies, and finds every root valid. Every
implementation takes the lock with `flock`, and a copying evaluation asks for a shared hold without
waiting to write its temporary root. So a copy made under the hold proceeds and only a collection
waits, and a miss waits only for a collection already running.

## When a collection starts

Maintenance starts a collection only when it finds the lock free, so it doesn't queue a collection
behind copies already in flight. It can't hand that lock to the collection, though. So a run whose
shared hold comes in the moment between the test and the collection taking the lock makes the
collection, and the end of the run that started it, wait for that run's copies.

## Runs adding the same path take turns

Runs adding the same path take turns, under one of a fixed set of locks taken in order. Lix checks a
path's validity again after its own lock through its path-info cache. That cache keeps a negative
answer for as long as `narinfo-cache-negative-ttl` once the process has looked the path up and
missed, so two adds at once could each write the path, the second deleting the tree the first is
reading.

## What a run leaves

Staging directories, evaluation databases, roots and every file written to be renamed into place are
named for the process that made them, and maintenance removes those whose process is gone. A stat
cache's temporaries go once no writer holds their lock, which the kernel drops when the writer ends,
so a writer in another pid namespace keeps its own. A store no run has used for 30 days goes with its
pins, its state and its twin, and a store with no mark yet, one another run has only just made, is
kept.

## Keyed copies are placed, not copied

The staged tree of a part is its copy, already hashed from the bytes staging read. The producer makes
it read-only with Nix's canonical mtime, and renames it into the store, each part on Rayon's pool. It
loads every registration into the store's database at once with `nix-store --load-db`, as each
evaluation's own database is loaded. An evaluator copying it would read, hash and write every file
again on one core while the miss waits.

A path counts as there only when the store's database holds it as valid, since a valid path is never
hashed again. A tree on disk at a path the database doesn't hold, which an interrupted collection or a
cleaned database leaves, is deleted and the copy placed, as Nix's own add does. The layer and the
locked nixpkgs are copied by an evaluation, which finds them already there after a store's first run.

## Where the store's state lives

A store's database, roots and collection lock are under its own `nix/var/nix`, unless that would put
the socket a copy hands its temporary root to past 104 bytes. That's the most a socket address holds
on macOS (108 on Linux). Lix 2.95 reaches a longer one through a helper whose failure it doesn't
retry, so a copy that starts while a collection gets ready would fail; Lix 2.96 retries it.

Then the state lives in a real directory of its own in the temporary directory, `$TMPDIR` or `/tmp`,
which the producer reads once with the cache home and hands the cache, and which only this user
can write, recorded in the store and made again when the record names no such directory. When the
temporary directory is cleaned, the next run starts on an empty database and copies again what it
needs.

The directory names its store and the process that made it, and goes with its store:

- a run that replaces it removes it;
- maintenance that forgets a store removes its state;
- maintenance removes any such directory its store doesn't record once the process that made it is
  gone, which takes the state of a cache removed by hand.

## The store's twin, for Lix

Lix reads a `local?root=` store at its real location, so a declaration's `./.` is where the copy lies
under the cache directory (lix `libexpr/eval.cc`, `EvalPaths::toRealPath`). An evaluator is asked
once, by evaluating a copy's root marker, whether it does, and the answer is kept with its identity.

For one that does, every evaluation runs against the store and against its twin at once, the twin's
on a thread of the job's own. The run starts half as many jobs at a time, so its evaluator processes
still number its cores. The two answers are compared with the twin's root written as the store's. A
batch whose answers differ is halved down to the project that differs, which is a `location`
failure; a catalog or toolchain context read that differs fails for its system.

Lix refuses a store under a symlink and resolves a symlinked store path to where it points, which
pure mode then refuses. So the twin, `<cache>/twins/<id>/located`, is real directories of hard links
to the store's files: a directory entry per file, once per copy, on the same filesystem.

A copy is mirrored by one run at a time, under a lock of its own, so runs that start together don't
each stage a tree of it; the next finds it there. Maintenance prunes each mirrored copy the store has
let go.

## A full disk is the disk's

A write into the cache that finds no space, the copying evaluation's or the staging's, is reported as
the cache's disk being full, naming the cache directory.

## The document

A composition's checked document is kept too, under every part's key and the `shikumi` program that
checked it, so a hit reads one entry and builds no checker's model of the declarations.

## No flake entry

Evaluating a flake copies the whole source tree into the store on every miss. The layer has a plain
entry point, and the lock's nixpkgs enters by its NAR hash. It comes from the host's store when the
tree is there, as it is once anything has fetched it, and is fetched into the private store with
`nix-prefetch-url` otherwise.
