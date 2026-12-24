# Invariants

[The philosophy](../philosophy.md) holds the laws every part keeps, such as using only what all
three Nix implementations share and having one owner per concern. These are the invariants this
design's own mechanisms hold, with the part that holds each and the check that proves it. The checks
are accepted targets like the rest of the architecture, except those marked current.

| Invariant | Held by | Checked by |
| --- | --- | --- |
| A computed `.drv` path matches each implementation's, bit for bit | [derivation synthesis](cutoff.md#derivation-synthesis) | the `conformance-*` gate checks against CppNix, Determinate Nix and Lix; current |
| Cached outputs are reproducible | [each backend](cutoff.md#early-cutoff) | its determinism check: two sandboxed builds, compared |
| A re-addressed output has no reference to its own store path | [early cutoff](cutoff.md#no-self-references) | `readdress` refusing it, checked on every implementation; current. Before that, the determinism check's scan for the output's own path |
| A cached output was produced with only its declared inputs visible | the Nix sandbox, or [Shikumi's own](sandbox.md) | the owned sandbox's escape tests in the gate, current; the sandboxed build re-checking [discovered inputs](rust-backend.md#what-a-backend-owns), a target |
| An asserted output is never shared until a sandboxed build confirms it | [provenance](provenance.md) | the push path's refusal, checked against every implementation; current |
| An output is recorded built here only on its own build's word that it ran in a sandbox | [provenance](provenance.md#what-a-build-says-of-itself) | the `conformance-*` gate checks, which restart each implementation's daemon sandboxed, unsandboxed, `relaxed` and with a path added, and the engine's tests, one for each clause; current on NixOS |
| Daemon operations work as an untrusted user | [store transport](store-transport.md#trust) | a run as an untrusted test user on every implementation, through each transport; current for adding `.drv` files and sources, building, reading NARs, indirect roots and collecting garbage |
| A cache row never names a copy that isn't there, and a copy a reader leased is never released from under it | [Shikumi's cache](cache.md) | `shikumi-cache`'s tests, which stop a landing at each of its steps, race two builds on one output, change a copy between builds and during a landing, and land while a reader holds its lease; current |
| A worktree never has two supervisors or a lost service | [service supervisor](environment.md#service-supervisor) | the four lifetime tests |
| Every Nix implementation serializes the same declarations and yields the same findings, for declarations that don't inspect the evaluator | [declaration layer](declarations.md) | the `registry-no-builds-*` gate checks, which hold each implementation's serialized declarations for every fixture, and its classified evaluation failures, to one tracked reference, and the registry crate's tests, which hold the document and the rendered findings those declarations give; current |
| A project's declaration comes out the same evaluated beside others as evaluated alone | [declaration layer](declarations.md#isolation) | the `registry-no-builds-*` gate checks, which compare every project of a failing fixture on one core with the same project focused on, and the producer's tests over every mix of failures; current |
| No builds during evaluation, no import-from-derivation | [declaration layer](declarations.md#no-builds-during-evaluation), evaluating through [the context cache](context-cache.md) | the `registry-no-builds-*` gate checks, one per implementation, which plant output reads in a declaration and in the catalog, a `builtins.exec`, and the toolchain context's `outPath`, that the producer has to refuse, or for the context compute without building, with a control that reaches each; current |
| An evaluation reads only the keyed files and the locked nixpkgs | [the context cache](context-cache.md) | the `registry-no-builds-*` gate checks, which plant a store path with its context stripped, an untracked file, `.git`, a file outside the repository, a symlinked directory, an absolute symlink, a file that isn't `.nix`, the clock, the host's system and a search-path lookup, each refused with a control that reaches it; current, with the limits under the context cache |
| The registry document holds no store paths and is identical across worktrees of one commit | [declaration layer](declarations.md) | the checker refusing a store reference or the repository's location, and taking the hash out of every store path a finding quotes, and the `registry-worktrees` gate check, which compares two worktrees with different untracked files and plants the location's name and a listing of the repository, which have to give the two the same findings while a control evaluating each checkout itself tells them apart; current, with the limits under the context cache |
| A cache hit is what a miss would give | [the context cache](context-cache.md) | the registry crate's tests, which change each part of the key alone and have to miss; current |

The owned sandbox's escape tests read undeclared files and store paths from inside it, and attack
its mounts, descriptors, network and process tree.
