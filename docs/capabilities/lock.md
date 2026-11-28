# Lock

One lock per repository, Shikumi's own, pins every input Shikumi fetches by hash. It's sharded so
two changes to different packages never conflict, and each line is one artifact a person can grep.

How it works: [the lock](../architecture/lock.md).

| Capability | Status |
| --- | --- |
| One lock per repository, Shikumi's own, at `shikumi.lock/` | Current |
| nixpkgs and nix-unit pinned by URL and NAR hash, fetched by hash | Current |
| JSON lines with a published schema, sorted, sharded by ecosystem and package | Current |
| A missing or broken lock refused, naming the file and line | Current |
| Third-party artifacts, such as crates and Maven artifacts, in the same lock | Accepted target |
| Native lock data reused where it carries a usable hash | Accepted target |

```fish
shikumi lock pin nixpkgs https://github.com/NixOS/nixpkgs/archive/<revision>.tar.gz
git add shikumi.lock
```

```text
shikumi.lock/lock.json
shikumi.lock/toolchain/nixpkgs.jsonl
```

```json
{"ecosystem":"toolchain","name":"nixpkgs","url":"https://github.com/NixOS/nixpkgs/archive/<revision>.tar.gz","narHash":"sha256-…"}
```

## One lock, sharded

`lock.json` names the contract and its version, and every other file holds the entries of one
package of one ecosystem, one JSON object per line, sorted. Two changes to different packages touch
different files, so they merge without a conflict, and each line is one artifact grep finds. Each
line has to be written exactly as Shikumi writes it.

The schemas are [`lock.schema.json`](../../crates/lock/schema/lock.schema.json) for `lock.json`
and [`lock-entry.schema.json`](../../crates/lock/schema/lock-entry.schema.json) for a line.

## Toolchain sources

nixpkgs and nix-unit are pinned as a tarball's URL and its unpacked tree's NAR hash, the hash a
flake's lock writes as `narHash`, so the same tree pinned either way is the same store path.
`shikumi lock pin` fetches the tarball with the host's `nix-prefetch-url` to hash it, or takes
`--hash`.

Producing the registry needs nixpkgs. Shikumi takes it from the host's store when that tree is there
and fetches it by hash otherwise.

## Read as Git tracks it

The lock is its tracked files, like everything else Shikumi reads, so a new shard is part of it once
it's added to Git.

## Third-party artifacts

Third-party artifacts, such as crates and Maven artifacts, are a target: content-addressed, one entry
per artifact in shards of their ecosystem, each becoming a fixed-output derivation. `Cargo.lock`
checksums are the sha256 of the `.crate` file, which an entry reuses. Where an ecosystem gives only
sha1 or nothing, as Gradle does, Shikumi records sha256 and the URL itself.

## One lock per repository

There are no per-directory copies.
