# Rust below the crate

A dev build of a crate starts from the session an earlier compile of it left, so an edit reuses
rustc's work inside the crate, on plain stable rustc. Sessions are checked before they seed, and what a
seeded build makes stays local until a sandboxed build confirms it.

How it works: [Rust below the crate](../architecture/rust-incremental.md).

| Capability | Status |
| --- | --- |
| Seeded incremental state for dev builds, on Linux, in the owned sandbox | Current |
| Seeded incremental state on macOS | Limited, waits on a macOS mechanism |
| Cross-crate reuse on an interface hash | Limited, waits on upstream rustc |

## Seeded incremental state

A build seeds from the worktree's own latest session first, and the latest snapshot when the
worktree has none. It runs with Cargo's codegen-unit count and the lld linker, and there's no custom
codegen driver. A crate whose build script generates code or sets variables seeds like any other.

`shikumi build` says how many units it seeded and from where, when it doesn't seed and why, and what
went wrong with a session, which costs speed and never fails a build.

## Sessions are trusted input

rustc doesn't verify its incremental cache, so only Shikumi produces sessions, and each is checked
before it seeds. A worktree's own is checked against the stats of its files recorded when it was
kept, so a session written after it was kept, or a file changed, added or removed, is a miss. A
snapshot is checked against the hash recorded with it, as it's unpacked.

Only a session a sandboxed build produced from an empty start may be shared. A session is used only
for the same crate, toolchain, target, flags, features, cfgs and the environment variables the crate
read; anything else is a miss.

## Warm-built outputs are asserted

Warm-built outputs are asserted and local. A seeded output is deterministic for its session but
usually not what a build from an empty start gives, as with Cargo. A reused object keeps the
line-table checksum of the source it was compiled from, so its debug info can name the earlier file's
checksum. A confirmation, or the unit's next build from an empty start, replaces it; builds with
different flags never confirm each other.

## macOS

macOS builds Rust per crate without incremental state and reports seeding as not supported, because
seeding needs fixed paths that only the Linux sandbox gives.

## Across crates

Nothing is reused across crates. rustc records each dependency's crate hash in a dependent, so a
dependent rebuilds; reuse waits on rustc recording the public-API hash there instead.
