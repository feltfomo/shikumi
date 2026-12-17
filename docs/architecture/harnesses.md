# What the harnesses share

The benchmark harness and the conformance harness each build Shikumi's own fixtures and give back
what those builds added to the store. Two crates hold that, so neither harness depends on the other,
and both build side by side in the gate.

## The fixture generators

`shikumi-fixtures`, in `crates/fixtures/`, owns the seeded generators of the workspaces the
harnesses build. The Rust workspace generator lays out a hub crate, layers of crates each reaching
it, and an optional large crate on top, from a seed and a shape. Its parameters are part of [the
benchmark records' contract](contracts.md), so a seed's workspace is the same bytes in every
release. Its random numbers come from a SplitMix64 written in the crate, since a library generator's
values may change between versions.

The bench measures builds of these workspaces and edits them for its rows. The conformance harness
builds them to check the engine against each daemon.

## Giving back the store

`shikumi-cleanup`, in `crates/cleanup/`, owns how a harness gives back the store paths a job added.
That's one `nix store delete --skip-live` per job over the paths still there, since every deleting
call sweeps the store's whole `.links` directory.

Its parts are the walk over what the job added,
the command's start, the names it's handed and the daemon's work. The daemon's work is split by the
lines it logs into its lock, its roots, its paths and its sweep. Each part runs under a mark the
caller gives, and the bench's mark times each as a job step. A failed delete quotes its log
without its per-path lines.

Before a collection, `settle` waits for the daemon's workers to let go of their temporary roots, as
a client sees its connection close before its worker has exited. It reads the daemon's
temporary-roots directory and the process table through one `Workers` input. The machine's are the
default, and a test plants both.
