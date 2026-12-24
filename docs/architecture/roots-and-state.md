# Roots and state

A worktree keeps its live outputs rooted through generations of manifests, and the daemon's
collection takes the rest. The action index, provenance records and every other piece of shared
state live in one per-user state database that every command writes through transactions.

What it gives you: [roots and state](../capabilities/roots-and-state.md).

## Action index

The action index is a Shikumi-level index of which unit outputs are known to exist locally and in
each binary cache, so the core asks a cache only for paths it expects to find. A cache can publish
one manifest per commit, so a fresh worktree fetches one manifest and then targeted NARs.

**Current:** the local index, a row per action's derivation naming the content-addressed output it
gave, whichever executor ran it, in the state database. It's a hint: what decides is the output's
home, a stat of the cache's copy or a hold of the store's, as [Shikumi's
cache](cache.md#one-home-per-output) says. A build that finds a row's output gone
forgets the row. The binary cache side is a target.

## GC roots

Each build's generation is identified by one manifest path computed over its whole live set, the
outputs the store is home to and those the cache is home to alike, which needs no store call. What's
added to the store and rooted is a second tree over the store part only: the outputs whose home is
the store. The worktree roots it at `.shikumi/g2/roots/`, beside a bounded number of previous
generations. A deleted worktree leaves a dangling root, which the next GC drops along with whatever
only it held.

**Current**, in `shikumi-outputs`:

### Manifests

A manifest is a content-addressed path listing the paths it names and referring to them. A set
larger than 4096 paths is a tree of manifests split by the paths' hash characters. A path's place
depends only on its own hash, so a build that changes a few outputs re-adds the few manifests above
them and finds the rest valid.

### Generations

`Generations` keeps a directory's newest generations, numbered, each a plain link to its manifest.
The directory registers one indirect root, `root`, on a manifest naming the kept generations'
manifests. The daemon's collector walks each root's closure on its own, so one root per generation
would walk every output they share once per generation; one root walks the union once.

A directory none of whose kept generations has anything in the store has no root, and nothing is
registered for it. It gets one with the first generation that does, and keeps it for as long as a
kept generation does.

Writers take the directory's lock file. Every link appears by a rename, and the new `root` replaces
the old one before an older generation's link goes, so the directory always roots a whole set of
generations.

A build whose set is the newest generation's adds no generation, so a no-op roots nothing new.
Anything else, a root a writer that died left behind included, gets a new generation.

### A build's set

A build's set is what its worktree needs kept until its next builds, each path local where the cache
is its home:

- its units' outputs;
- the plan's fetched inputs the cache holds, so no eviction makes the next build download them
  again;
- what each placed output names in the store, itself or through others the cache holds.

`Rooted` in `shikumi-outputs` is the set, and the one rule for what of it is local.

Each generation lists its identity and the paths it holds locally in a file beside its link, written
before the link. So the next build, a no-op among them, finds them without the store. A dropped
generation's list goes with its link, and what it listed stops being live.

### Writing by files alone

A generation whose store tree's top is the newest generation's, and whose root over the tops that
stay is the root the link names and the daemon has registered, is written by files alone. So is one
with nothing in the store, in a directory where no kept generation has anything there. That's a link
to the same manifest and its lists, and an older generation dropped by removing its link and its
lists. Telling takes two computed paths, two links read and the root's registration. The trace says
which a write was, `rooting-files` or `rooting`.

A write that changes the store part adds the store tree and registers the root. A build that leaves
its runs' keeps to the worktree's ingest owner leaves that write to it too, since it starts one
anyway: it names its set beside the generations, and the owner writes it.
`ingest.lock` keeps one writer at a time, as [execution](execution.md#the-generation) says.
`PendingGeneration` in `shikumi-outputs` reads the named set.

### A moved worktree

A worktree moved or copied keeps its links, but the daemon's registration of its root names where
the link was made, so the next collection would drop it and take what it roots. The next build
registers the root again when the registration doesn't point back, whether its set changed or not. A
build in the owned sandbox leaves that to its owner, as it leaves any write that needs the store.

### The no-op guards

A build that roots its outputs decides from files whether it needs the daemon at all. Its guards are
the variants of `Guard` in `shikumi-outputs`, each beside what it holds. They read links, the
generation's lists and stat paths, never the store's database. They're worth their checks because a
connection costs the daemon's start, and Lix starts a whole process for each connection on every
platform, where CppNix and Determinate fork without exec.

A validity query reads only the database's registrations, never the files, so a path removed outside
Nix's rules passes it and fails the stat. The one case the query catches and the guards miss is a
registration lost with its files still there.

The guards take the registrations to be under `/nix/var/nix/gcroots/auto`, as CppNix 2.35.3 and Lix
2.95.4 and 2.96.0 make them (`addIndirectRoot` in `gc.cc`). How they behave on installs outside
NixOS, Determinate's daemon among them, isn't verified; a daemon that keeps its registrations
elsewhere fails the registration guard. That costs a build of derivations a query, and one in the
owned sandbox its owner's registering the root again.

### Only through the local daemon

The link is on the daemon's machine, so a root goes through the local daemon only, and the `ssh-ng`
transport refuses it.

### Holds

Every check whose answer decides what's reused, named or rooted is a hold, not a bare validity
query. The transport takes the daemon's temporary roots on the paths, on a connection kept for the
hold, and then asks which are valid. A path found valid stays valid until the caller drops the hold,
whoever collects meanwhile.

A hold grows: a build puts every check it makes into one, rooting its outputs included, on one
connection. The hold takes it from the pool's idle ones or opens it on its first check, so it pays
at most one handshake however many it makes. Checks made at once go to the daemon together, as one
request, so a thousand units finding index hits at once wait for a few round trips, not a thousand
in turn.

Building a manifest tree, writing a generation, re-addressing and pushing each hold what they found
until they've added, rooted or uploaded it. A path about to be produced is held before it exists.
One derivation per unit holds a unit's `.drv` and its output before adding the one and building the
other, so each stays held whichever connection or process adds, builds or reads it.

The CLI transport keeps no connection between commands, so a hold keeps a process instead,
`nix-store --serve --write`. Its serve protocol takes a temporary root on every path it's asked
about, valid or not yet, and keeps it until the process exits. It exits with its holder, killed or
not, once its input closes.

## Last uses

The state database keeps when each output was last used, shared by every worktree, since the Nix
collector has no notion of it. [The cache's eviction](cache.md#eviction) ranks outputs by it.

## The record of store paths

Every path Shikumi puts in the Nix store has a row in the state database, with who added it: a build
or its owner. The row is committed, and on the disk, before the add. So a crash leaves a row with no
path and never a path with no row, and everything Shikumi added can be found and freed.

`Recording` in `shikumi-cache` owns it. It wraps the store an engine or an owner is given, so every
add either makes goes through it, a manifest `shikumi-outputs` adds among them. A derivation's
outputs get their rows with its `.drv`, since the daemon registers them as it builds. Only a path
the store was found to lack gets a row: one that was there already is someone else's to free.

The record and the table of worktrees are what a later generation reads to retire this one, so
neither's columns change their meaning.

## Non-redistributable marks

Non-redistributable marks travel with an output, and the push path refuses to upload a marked path
to a public cache. They're current, in the same record as provenance.

## One owner for shared state

Commands run concurrently: two builds in two worktrees, or a build beside a format. The action
index, provenance records and last-used times live in one per-user state database that every command
writes through transactions, so the database is their single owner. Each worktree's root generations
are written by atomic rename under a per-worktree lock. The database's schema is versioned, as
[generations of Shikumi](#generations-of-shikumi) explains.

**Current:** `shikumi-state` owns the file, `state.sqlite` under `$XDG_STATE_HOME/shikumi/g2`, and
is the only code that opens it. It holds:

- provenance records, with each output's home and its non-redistributable mark;
- what each output whose home is the store refers to, so a build that finds it there asks no
  daemon;
- the local action index, with each binding's origin and every output each derivation gave;
- the source-reads index;
- when each output was last used;
- the record of store paths;
- the records of kept incremental sessions;
- what's known of each derivation's reproducibility;
- which metadata output each codegen output's compile released, so a pair is reused whole;
- Shikumi's cache's rows, which `shikumi-cache` reads and writes;
- the registry of the user's worktrees.

`CHANGES` in `shikumi-state`'s `schema` module creates each table and says what it holds.

### Transactions

It's SQLite in WAL mode, so reads run beside a write. Every write transaction starts with `BEGIN
IMMEDIATE`, taking the write lock before it reads, so two commands can't both read a value and lose
one's update. A transaction that finds another command holding the lock waits for it.

### Durability

A commit's durability is a property of what it wrote, each kind of write declaring what losing it
costs. `Kind` in `shikumi-state`'s `durability` module is the one list, and another crate prepares
a statement that can write only by naming a kind.

- A commit carrying a provenance record, a record carried to a content-addressed path, or a
  confirmed or refused one waits for the disk before anyone hears it committed. A path the push only
  reaches passes with no record, and a derivation built from an input with no record is recorded
  built. So a record lost to a power cut while the daemon's registration survives would let an
  asserted output's bytes reach a shared cache.
- An eviction waits too, since it changes provenance records. So does a write of where the cache
  holds a path, and of its landing: lost, a record would name the cache as a home whose copy no row
  says where to find, or a front-tier copy the owner already removed.
- A commit of writes whose loss is only a miss doesn't wait. `Kind` marks each such kind `Lossy`,
  with what losing it costs. The database runs `synchronous=NORMAL`, whose WAL keeps it whole and
  can lose only the last commits, and a durable commit syncs the WAL, which makes every earlier
  commit durable with it.
- A group mixing both waits.

A reused source-reads record is refreshed only once it's older than a quarter of its expiry, once
per build, so most builds that reuse one write nothing.

### The committer

A process's writes have one owner, its committer: a thread with its own connection that takes every
write queued for it into one transaction, each under a savepoint, and answers each caller once that
transaction has committed. A write that fails rolls back alone. A wide build's units finish by the
thousand, so their records share a few commits rather than each paying an fsync in turn behind the
lock, and the lock is only ever contended between processes. The queue is bounded, and the committer
ends with the database, after answering what's queued. A caller that traces its write gets back when
each part of it ran: its wait in the queue, the transaction's wait for the write lock, the group's
other writes before and after its own, its own run, the commit, and any WAL sync, with the WAL's
size in pages as the commit wrote it.

Only the committer ends its transaction. A statement can end it from inside a write, as an
`OR ROLLBACK` whose constraint fails does, so the committer looks after each write whether its
transaction is still open. Where it isn't, the whole group fails, each write is told why, and the
ones after it don't run. A hook on the connection rolls back any commit the committer didn't ask
for, so what that write goes on to do doesn't commit by itself either.

The committer's connection never checkpoints: SQLite's automatic checkpoint is off on it, and its
start fails if SQLite refuses that, so no commit pays for the WAL's size. The WAL is copied into the
database by a worktree's owner, with a passive checkpoint after its upkeep, and no build checkpoints
before it returns.

### Reads

Reads run off the runtime's workers: an async caller's on Tokio's blocking pool, and a unit's own
lookups in dataflow inside its decision's job on the data-parallel pool. No more run at once than
the connections the database keeps open for them, and a read past them waits for one to come back.
So a wide build's thousand lookups queue for a connection rather than each opening one.

### Generations of Shikumi

Every binary belongs to a generation, whose directories are its own wherever Shikumi keeps anything:
the user's state and cache, the memory root and each worktree. `generation` in `shikumi-state` names
them, and `g2` is the one these docs describe. So a binary of another generation reads and sweeps
nothing of this one. Only a worktree's placed executables, in `.shikumi/bin`, are shared, since a
person runs a program at one path.

The database's header holds two numbers. A binary opens any database whose compatibility number is
its own, one a later binary added to among them. That number changes only when an older binary could
misread the database or write it wrong, which starts another generation. The schema's version counts
the additive changes, each made under the write lock by the first binary that knows it.

A change can also remake every derivation without starting a generation, as when each came to start
with `shikumi-witness`. Nothing built before is reused then, so a worktree's own directory holds a
file, `form`, naming the form its derivations last took. The first build of a new form in a worktree
an older one built in says why it started cold. An older binary neither reads nor writes the file.
