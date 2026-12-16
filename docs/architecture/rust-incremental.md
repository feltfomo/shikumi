# Rust below the crate

Dev builds reuse work inside a crate through seeded incremental state, on plain stable rustc, Linux
first. Each crate builds with Cargo's codegen-unit count and links with lld, and there's no codegen
driver. A worktree keeps its own latest session per crate, and a worktree without one seeds from the
newest session another worktree kept.

What it gives you: [Rust below the crate](../capabilities/rust-incremental.md).

**Current:** seeding, in `crates/engine/src/warm.rs` for the engine's side and the Rust backend's
`SessionKey` for the key. The builder leaves a compile's sessions as rustc left them, with the
environment the compile read beside them. Every worktree's sessions are in
[Shikumi's cache](cache.md), a directory per worktree named for its roots directory, and each kept
session's record is a row of [the state database](roots-and-state.md#one-owner-for-shared-state).

## Warm state is trusted input

A unit starts from a session of an earlier compile, which changes how fast it builds. rustc doesn't
verify its incremental cache, so a wrong session can change what it produces. Only Shikumi produces
sessions, and only on this machine: no session leaves it. Warm state never crosses into a unit's
declared inputs, so it never changes a unit's identity.

## Output families

Confirmation is within an output family: builds with the same flags, incremental mode included,
compared by bytes. Both executors give the same bytes for the same action from the same start: an
unseeded owned run and a derivation agree byte for byte, and the conformance checks compare those.

A seeded run doesn't start from the same place. After an edit, rustc reuses objects and metadata from
the session, so the seeded output is deterministic for its seed but usually differs from what a build
from an empty start gives. Reused objects keep the previous source's line-table checksums, and
metadata can order records differently, as Cargo's own incremental output does. A seeded output
therefore stays asserted and local.

It stops being used when its unit's next unseeded build or a confirmation in its family replaces it.
A mismatch points the action index at the built output, as any mismatch does, and an asserted output
never takes a built one's place there.

Families don't confirm each other, CI's non-incremental release build included, and a shared cache
keys its entries by family. Above opt-level 0, warm and cold builds also differ because of rustc's
incremental ThinLTO. CI and the push path build cold under the sandbox, so shared caches hold only
built outputs.

## Finding a session

A session is keyed by the crate's identity plus the toolchain's store path, the target, the output
family's flags, the resolved features, and the flags its build script's run gives rustc: its cfgs and
link directives, with the run's own path written as one name. A different value for any of them is a
miss. The key names each input by its unit rather than its store path, so an edit doesn't move it, and
a build script that runs again and gives the same flags keeps the crate's session, as Cargo's
incremental session outlives a script's rerun. The variables a script sets, and the others the
crate's dep-info says it read, are recorded with a session and checked against the build's own
before it's seeded.

A compile that doesn't use a session it could have is told why, once, in the build's output: a key
another run holds, a session that changed since it was kept, one whose recorded reads don't suit
this build's, or one that recorded none. A compile with no session for its key, as on a first build,
says nothing.

## Lifecycle

A session works and rests in one place: its key's slot in its worktree's sessions directory, with a
lock per key beside it. A run takes the key's lock and works in the slot until its session is kept
there or given back, so no session moves through a directory other keys share. A run whose key
another run holds, and a build without a worktree, work in a directory of their own, and keep
nothing.

A build seeds from the worktree's own session first. Where the worktree has none for the key, or its
own doesn't check out, it seeds from the newest session of the key another worktree kept, as the
database's rows order them, under that slot's lock, taken without waiting so no two runs wait on each
other:

- A live worktree's slot is linked: its files are hard-linked into this worktree's slot, so the two
  share every file rustc will never write again. The links move the donor's ctimes, so its record is
  taken again under its lock, from the digests it had, and it still seeds its own worktree's next
  build.
- A gone worktree's slot, one whose roots directory is gone, is adopted: renamed into this worktree's
  slot whole, with its record, so nothing is copied and the gone worktree keeps nothing of it.

A keep records the session as it ends, in the same step as the keep, by the build or by the owner the
build hands the keep to. So every session a run leaves is another worktree's seed once it's kept, with
no step after it that a build could pre-empt or a crash could skip. A keep starts the writeback of the
files it hashed, with `sync_file_range` and `SYNC_FILE_RANGE_WRITE`, and doesn't wait for it: it's a
hint that has the kernel flush what rustc wrote while the machine has time, and nothing waits on it or
reads its result. Nothing is synced.

The owner keeps every session a build handed it at once: it walks and hashes them all beside each other
on the data-parallel pool, and writes them to the state database in the order they're hashed, then
lets each one's key go and starts its writeback. The writing thread does that itself, never through
the pool, where it would wait behind every hash still queued. A transaction writes keeps until the
scheduling bound has passed since it began, one at least, since a build may wait on any one key and a
transaction lets its keys go only once all of them are written. A row's cost is known only once it's
written, so a dear one ends its transaction rather than one sized by what earlier rows cost.

So a key goes soon after its own hash, whatever the rest of the build's keeps still have to hash or
write; the keeps cost the owner about a pass over their bytes spread on every core; and each part of
a keep, its walk, hash, record and writeback, is a span of the owner's trace. The record is split as the state
database's committer timed its write: the queue, the transaction's wait for SQLite's write lock, the
other writes grouped with it, its rows and the commit, each a span of its own.

## Where a run works

Under the owned sandbox, a run's slot is bound writable at `/build/incremental` in its sandbox, and the
builder points rustc's incremental directory there. So the session stays in its slot whatever
filesystem the run's output is on.

rustc's work directory is inside the session, on the session's mount, since rustc hard-links each work
product between its work and the session. The builder moves what rustc made into the output by a
rename, or by a copy where the output is on another mount. rustc's incremental directory is untracked
and a session is found by crate name inside it, so the bind costs no reuse. A run that stops at its
metadata works in its own `/build` and copies its one file.

The bind is the slot's own for the run, inside its scratch, so it goes with the run however the run
ends, and nothing has to bring a session home after a killed engine. A derivation's build has no slot,
and keeps its session at the fixed path its action names, which goes with the build.

## What a run replaces

Shikumi removes no session rustc replaced. rustc collects its own, inside its process, when it loads
a session and again once it has finished its own. rustc 1.99.0 deletes every finished session but its
own and the most recent other (`load.rs` 197-205 and `fs.rs` 296-350 and 590-866,
`all_except_most_recent`). rustc 1.100.0 deletes every finished session it can lock, so a finished
compile leaves its own alone (`fs.rs` 277-354 and 555-771). Both are in
`compiler/rustc_incremental/src/persist/`.

That happens after the engine checked the session it bound and before the keep records what rustc
left. So a removed session's links into the kept one, whose ctime the removal moves, never read as a
change since the keep. The kept session is whatever rustc left: under 1.99.0 two sessions of a crate
at most, as under Cargo, and under 1.100.0 one.

rustc never writes into a file it inherited, which is what lets a slot share files with its seed and
with another worktree's slot. In `compiler/rustc_incremental/src/persist/`, the same at 1.99.0 and
1.100.0, `save_in` in `file_format.rs` removes a file before it writes one of the same name, the dep
graph is written to a staging file renamed into place (`save.rs`, `load.rs`), and work products are
hard-linked (`work_product.rs`).

## What a keep leaves to remove

A keep records the session where it is and removes nothing. These are renamed whole into the
worktree's sessions directory's set-aside, which shares no inode with a kept session:

- a slot given back that rustc had finished a session in;
- a session a seed was refused for;
- a slot that's unusable or past its bound.

The worktree's ingest owner removes the set-aside once it has let the ingest lock go, with the run
directories builds set aside in the engine's work directory, as [execution](execution.md#one-rule)
says. So no build waits for either, and a wait for the owner waits for all of it. A build that hands
the owner nothing starts it only to remove, in a process group of its own, handing it the owners'
running lock it took, and goes on.

A remover holds the set-aside's lock, so the next one waits and finds whatever came meanwhile, and
takes the directory once it's empty, so a build tells there's something to remove from one stat. A
crash between a rename and the removal leaves only whole trees nobody reads, which the next remover
takes. Where no owner can start, the build removes them itself.

## However a run ends

rustc works in a session of its own and lets the session it was given go only once its own is
finished, and the next compile passes over a working session it finds. rustc 1.99.0 hard-links the
given session's files into its own as it starts and never changes the given one. rustc 1.100.0 reads
the given session where it is, and empties it when it can't use it: a session it finds out of date or
can't read has every file removed, its name kept (`invalidate_old_session_dir`, `fs.rs` 358-374,
called from `load.rs` 206-213).

So a run that fails, a run a sibling's failure or a dropped build stopped, and a run whose process was
killed all give the session they took back to the worktree as they left it. One that 1.100.0 emptied
goes back empty, and the next compile seeded from it starts over, as from no session. The reads file the
builder removed as the run started is put back from a record the run kept, and the session's record
is taken again as it goes back: at once, when the build ends, or at the next build. One in which rustc
finished a session of its own holds that session, not the seed, and goes instead.

A run that failed in memory for want of room after rustc finished keeps its slot instead, for its run
again on disk, which places rustc's work from it ([a stopped compile](#a-stopped-compile)).

Each run owns its slot through its key's lock, held until the session is kept or given back, which the
kernel releases when its process ends. A killed run's slot is given back by the next run that takes
the key's lock, whatever pid namespace either process was in. A slot another run holds is passed over,
by a seed and by the bound alike.

A slot whose keep the build handed its worktree's owner is held until that keep is made. As each run
ends, while it still holds its key, it also takes the key's keeping lock, exclusively, a second lock
only a keep or a give-back ever holds, and the keep lets it go after the key's lock, a `keep-mark`
step on the run's chain. So the build's end hands its keeps over already marked, waiting on none of
them however many it made. A keeping lock that can't be taken is a warning naming it, and its keep
goes unmarked.

A slot a build lets go before its run is kept, a failed build's or a dropped one's, is given back
under the same lock. It's taken as the slot is let go, or a marked run's own mark is kept, and let go
after the key's lock once the slot is back. So a build started again at once waits for that
give-back as for a keep, and seeds from the session it hands back.

A run that finds its key held looks at the keeping lock by taking it shared, without waiting: had, the holder is a run, and it goes
on unseeded at once; refused, a keep or a give-back holds it, and the run waits for that one key,
shared, a `seed-wait` step in its trace, then seeds from the session it hands back. A look only ever holds the
lock shared for an instant, so it can delay a keep marking itself but never stop it. No run waits on
another run, and a keeping lock's file left from a keep that died says nothing, since its holder's
lock died with it.

A build joins its warm work before it returns, failed or not. Warm state is a cache: anything that
goes wrong with it, a slot that doesn't check out included, is a warning, and the unit runs unseeded.

## Bounds

Only the latest session per key is kept in each worktree's slot. That holds what rustc left: under
1.99.0 a crate's newest session and the one before it, two sessions of disk a crate, whose files share
the work products the newer reused, and under 1.100.0 the newest alone. A linked slot in another
worktree shares them too.

After each build that ran a unit, a slot nothing took, copied, linked from or kept in seven days goes,
unless a run holds it, and past 8192 slots the ones used longest ago go too. A slot's use is its row's.
No one build's size sets the bound, so selections of different sizes keep each other's sessions. A
build that ran nothing kept no slot, so it leaves the bound, and its look at every slot, to the next
build that runs one.

A gone worktree's slots stay to be adopted until the same age takes them: each build that runs a unit
bounds every gone worktree's sessions directory by it too, setting its slots aside in its own
worktree's set-aside, and removes the directory once it's empty. A sessions directory found beside a
worktree's roots, which no build writes, is set aside there for its remover.

## Integrity

A kept session's record holds every file's stat and digest, and the boot it was taken in, as
shikumi-stat's `Kept` writes it. A keep hashes each file rustc wrote; a file the seed held keeps the
seed's digest, known by its inode, size and modification time, so a session that reused most of its
seed hashes only what's new. Each file is stat'ed once, by the walk that lists it, and a keep's record
is timed by one clock file the build holds open, so no stat is recorded in the tick its file changed
in.

One rule decides whether a slot checks out, the stat cache's:

- A file whose stat is the one recorded, in the boot that recorded it, holds by its stat.
- Otherwise its digest decides: the file is hashed, and holds only with the bytes it was kept with.
  A link made to it or removed from it moves its ctime and lands here, as does every file after a
  reboot, since an unclean end can leave a file torn with the stat it had.
- A file added, removed, or without a digest is a miss.

A slot that held only by its bytes is recorded again from the digests it had, so after a reboot each
slot is hashed once and checked by its stats after. A torn file fails its digest, and its slot is a
miss. The boot reaches Shikumi through one input, the stat crate's `Machine`, which each binary
makes once at its start and hands to the state database, the stat cache and the kept source trees,
and for which a test names a boot file of its own. A reader given none trusts no stat from any boot.

It doesn't catch the disk's own corruption between a check and the compile that reads the session,
and nor does Cargo's target directory. rustc itself doesn't verify the session it's given, so these
checks are the only integrity there is.

## A stopped compile

Under the owned sandbox, a metadata unit never runs rustc on its own: it takes its output from its
pair's one process, which releases it once rustc writes the `.rmeta`. A process that fails in memory
for want of room runs again on disk, once, as [the memory root](memory-root.md#a-filesystem-that-fills)
says. So a pair's two outputs come from one compile, from one session, as
[cutoff](cutoff.md#pairs-are-reused-whole) needs. Under derivations each unit is a derivation of its
own, and each starts from an empty session, so the two agree.

The builder says on its tool line when rustc exited with success. Its placing copies into an output on
another mount and leaves rustc's work whole until all of it is placed, so a placing that fails part
way leaves the work in the session. A run again told `SHIKUMI_RUST_BUILDER_PLACE` places that work and
starts no rustc, releasing the `.rmeta` first, for a metadata unit still waiting on the pair. The
engine removes that work, the path the Rust plan's warm description names, whenever it seeds a run
from the session, and never for a run again that places. The builder places only regular files and
refuses any other entry by name, so nothing a stopped or killed run left reaches an output.

## macOS

Seeding needs the session at a fixed path, which only the Linux sandbox gives. macOS has no mechanism
for one, so it builds Rust per crate without incremental state and reports seeding as not supported.

## Cutoff by fingerprint

This section is designed and not built. Byte-identical outputs aren't the only cutoff signal: a JVM
backend could key downstream compiles on an ABI jar's hash, and a public-API hash could key
dependents on a crate's interface. The core would keep one memo table for these.

Its entries are owned by the backend that defines the fingerprint, and each carries the backend's
**load-compatibility condition**: when a reused output is still accepted by whatever consumes it.
Reused outputs are asserted under the provenance rule.

- Across crates, Rust reuse is off. rustc records each dependency's crate hash (SVH) in a dependent's
  metadata and refuses a dependent built against a different one. Reuse turns on only once rustc
  records the public-API hash there instead. The failing case is run to confirm the check before
  anything relies on it.
- [Early cutoff](cutoff.md#early-cutoff)'s re-addressing is the case where the fingerprint is the
  output's own bytes.
