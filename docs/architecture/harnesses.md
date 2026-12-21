# What the harnesses share

The benchmark harness and the conformance harness each build Shikumi's own fixtures and give back
what those builds added to the store. Two crates hold that, so neither harness depends on the other,
and both build side by side in the gate. The platform matrix runs the conformance harness again,
on other distributions' Nix.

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

## The platform matrix

`shikumi-platform`, in `crates/platforms/`, owns the matrix: it drives each machine's VM, runs
the checks inside it and judges them. One binary plays three parts, each where it runs.

```mermaid
graph LR
  run["run, on the host"] -->|"nix build, one machine at a time"| vm["vm, in the machine's Nix build"]
  vm -->|"QEMU: install, run, a boot per fault"| guest["guest, as root in the VM"]
  guest -->|"each check as the untrusted user"| checks["conformance, sandbox, registry, no-op"]
  guest -->|"report on the results disk"| vm
  vm -->|"result.json"| run
```

- **`run`** builds the shared payload, then each machine's build. It lists the paths a build
  adds before starting it, from the derivation's closure, and watches free space while it runs.
  After each machine it hands those paths to the caller's command and fails if any is left.
- **`vm`** runs inside a build that requires KVM. It makes an overlay of the image for the
  install, then overlays of the installed disk for the run and each fault, so every one starts from
  the same installed disk. A boot ends when the guest powers off or its deadline passes.
- **`guest`** reads the machine's facts and runs each check through `runuser --login`, timing it
  by the whole guest's busy CPU, so the daemon's builds count. A conformance run's report is its
  stdout, read through the harness's report contract for the planted case and the counts. It
  writes the report the `result.json` contract carries.

The guest and the host talk through disks, not a network or a shared filesystem, since every
distribution's kernel reads a virtio disk and not every one ships a 9p or virtiofs driver. The job
disk names the boot's phase, and the guest writes a tar of its results over the results disk. The
payload's binary cache is an ext4 image built once for all machines, mounted read-only and seen
through a writable overlay, since Nix may write into a cache it reads.

A machine's run costs its image's download, the payload's import into its store, and its checks,
the conformance harness's three transports most of all. Each fault boot reruns only its own check.
