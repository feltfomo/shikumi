# Rust below the crate

Dev builds reuse work inside a crate through seeded incremental state, on plain stable rustc, Linux
first. Each crate builds with Cargo's codegen-unit count and links with lld, and there's no codegen
driver. A worktree keeps its own latest session per crate, and a snapshot in Shikumi's cache is the
fallback when it has none.

What it gives you: [Rust below the crate](../capabilities/rust-incremental.md).

**Current:** seeding, in `crates/engine/src/warm.rs` for the engine's side and the Rust backend's
`SessionKey` for the key. The builder leaves a compile's sessions as rustc left them, with the
environment the compile read beside them. A worktree's sessions are in `.shikumi/roots/sessions/`
beside its root generations. The snapshots are the state database's `snapshots` table, each a file in
the cache's disk tier or a store path, and a build keeps its units' last ones in its generation.

## Warm state is trusted input

A unit starts from a session of an earlier compile, which changes how fast it builds. rustc doesn't
verify its incremental cache, so a wrong session can change what it produces. Only Shikumi produces
sessions, and a snapshot is shareable only when a sandboxed build produced it from an empty start; one
a seeded build wrote is local. Warm state never crosses into a unit's declared inputs, so it never
changes a unit's identity.

## Output families

Confirmation is within an output family: builds with the same flags, incremental mode included,
compared by bytes. Both executors give the same bytes for the same action from the same start: an
unseeded owned run and a derivation agree byte for byte, and the conformance checks compare those.

A seeded run doesn't start from the same place. After an edit, rustc reuses objects and metadata from
the session, so the seeded output is deterministic for its snapshot but usually differs from what a
build from an empty start gives. Reused objects keep the previous source's line-table checksums, and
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

A build never writes into a snapshot. A worktree keeps its own latest session per key, in a slot of
the key's own in its sessions directory beside its root generations, with a lock per key. That
directory is in [the memory root](memory-root.md) when the worktree is.

A build seeds from the worktree's own session first. A run takes the key's lock and works in the slot
until its session is kept there or given back, so no copy sits on the waiting path and no session
moves through a directory other keys share. A run whose key another run holds, a copy's, and a build
without a worktree work in a directory of their own, seeded from a copy where there's a session to
copy, and keep nothing.

A snapshot is the fallback when the worktree has none: a first build, or a build whose own session
didn't check out. A build that didn't start from its worktree's own session publishes the one it
leaves as a snapshot in [Shikumi's cache](cache.md): a NAR in a file, written under a temporary name,
synced and renamed into place. It's then recorded in [the state database](roots-and-state.md#one-owner-for-shared-state),
off the units' waiting path, by the worktree's ingest owner or the build where none runs. Two
concurrent builds of one crate each publish a complete snapshot or nothing; whichever records last is
the one other worktrees fall back to.

A worktree's generations keep, beside its outputs, the snapshot each unit published last, until the
unit publishes another or leaves the plan. So a build seeded from its own sessions, which publishes
none, keeps the ones it has. A snapshot no generation keeps goes with the cache's eviction.

A drained build's runs work on copies of their sessions on disk, as [the memory root](memory-root.md)
says, and leave the worktree's sessions as they were. Each session such a run leaves is published
after the build by the worktree's owner, in its upkeep lane: shareable where it started empty, local
where it started from a seed. So a drained build refreshes its units' snapshots, not their slots. A
build of the user's that starts before the lane gets to one pre-empts it: the session is removed
unpublished, the snapshot stays the one before, and the owner's trace line counts it in
`dropped_sessions`.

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

Shikumi removes no session rustc replaced. rustc 1.99.0 collects its own, inside its process, when it
loads a session and again once it has finished its own. It deletes every finished session but its own
and the most recent other (`load.rs` 197-205 and `fs.rs` 296-350 and 590-866,
`all_except_most_recent`, in `rustc_incremental/src/persist/`).

That happens after the engine checked the session it bound and before the keep records what rustc
left. So a removed session's links into the kept one, whose ctime the removal moves, never read as a
change since the keep. The kept session is whatever rustc left, two sessions of a crate at most, as
under Cargo.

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

rustc 1.99.0 never changes the session it was given while it compiles. It hard-links the last finished
session's files into a working session of its own and lets the old one go only once the new one is
finished, and the next compile passes over a working session it finds.

So a run that fails, a run a sibling's failure or a dropped build stopped, and a run whose process was
killed all give the session they took back to the worktree as they left it. The reads file the
builder removed as the run started is put back from a link the run kept, and its stats are recorded as
it goes back: at once, when the build ends, or at the next build. One in which rustc finished a session
of its own isn't the seed any more, and goes instead.

Each run owns its slot through its key's lock, held until the session is kept or given back, which the
kernel releases when its process ends. A killed run's slot is given back by the next run that takes
the key's lock, whatever pid namespace either process was in. A slot another run holds is passed over,
by a seed and by the bound alike.

A build joins its warm work before it returns, failed or not. Warm state is a cache: anything that
goes wrong with it, a slot that doesn't check out included, is a warning, and the unit runs unseeded.

## Bounds

A worktree's sessions go with its root directory, and only the latest per key is kept. That holds what
rustc left: a crate's newest session and the one before it, two sessions of disk a crate, whose files
share the work products the newer reused.

After each build that ran a unit, a slot nothing took, copied or kept in seven days goes, unless a run
holds it, and past 8192 slots the ones used longest ago go too. No one build's size sets the bound, so
selections of different sizes keep each other's sessions. A build that ran nothing kept no slot, so it
leaves the bound, and its stat of every slot, to the next build that runs one.

## Integrity

A snapshot is addressed as a store path, and the seed that restores it hashes its file as it unpacks
it, against the hash in its row. So one that changed is forgotten and its unit runs unseeded;
substitution from a cache verifies its hash.

A worktree's own session has no store path, so the stats of its files are recorded when it's kept,
through shikumi-stat's stat cache, and checked before it's seeded. A file written, added or removed
after the session was kept is a miss. Each file is stat'ed once, by the walk that lists it. A keep's
stats are timed by one clock file the build holds open, stamped and read for each keep, and a check
reads the stats alone.

A session kept in another boot is a miss, as the stat cache's rule for a boot says, since an unclean
end can tear its files and keep their stats. A file changed in the same clock tick its stat was
recorded in could keep every stat field. So the stat cache's rule for that tick holds such a file to
its bytes, and a symlink to its target, never what it points at. That catches any write to a kept
session.

It doesn't catch the disk's own corruption, which a snapshot's hash doesn't guard against either once
it's restored, and nor does Cargo's target directory. rustc itself doesn't verify the session it's
given, so these checks are the only integrity there is.

## A stopped compile

A metadata unit run alone stops rustc at its `.rmeta`, which leaves its session unfinished, so the
next run seeds from the last finished one. It's seeded from a copy of its worktree's session, never by
taking it, and keeps and publishes nothing.

## macOS

Seeding needs the session at a fixed path, which only the Linux sandbox gives. macOS has no mechanism
for one, so it builds Rust per crate without incremental state and reports seeding as not supported.

## Cutoff by fingerprint

Byte-identical outputs aren't the only cutoff signal. The JVM backend can key downstream compiles on an
ABI jar's hash, and upstream rustc's planned public-API hash keys dependents on the interface. The core
keeps one memo table for these.

Its entries are owned by the backend that defines the fingerprint, and each carries the backend's
**load-compatibility condition**: when a reused output is still accepted by whatever consumes it.
Reused outputs are asserted under the provenance rule.

- Across crates, Rust reuse is off. rustc records each dependency's crate hash (SVH) in a dependent's
  metadata and refuses a dependent built against a different one. Reuse turns on only once rustc
  records the public-API hash there instead. The failing case is run to confirm the check before
  anything relies on it.
- [Early cutoff](cutoff.md#early-cutoff)'s re-addressing is the case where the fingerprint is the
  output's own bytes.
