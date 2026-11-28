# Languages

Each language backend cuts its compiler pipeline where an output can be cached on its own. Rust is
built: a Cargo workspace builds through `shikumi build`, per crate, with incremental state reused
inside a crate on Linux. The other languages are targets, with the cut points known so far.

How it works: [language backends](../architecture/rust-backend.md#what-a-backend-owns).

| Language | Cut points | Status |
| --- | --- | --- |
| C | header discovery, compile to `.o`, archive for shared layers, check steps gating link, link | Accepted target |
| Rust, per crate | metadata, codegen, build scripts, proc macros built for the host, link | Current |
| Kotlin and Java | per source set, with ABI-jar cutoff through `jvm-abi-gen` | Accepted target |
| Python, Nushell | format, lint and test steps; no compile | Accepted target |

Rust has three parts of its own: [the Rust backend](rust-backend.md), which builds a Cargo
workspace, [Rust sources](rust-sources.md), which says what a unit is built from, and
[Rust below the crate](rust-incremental.md), which reuses work inside a crate.

## C

Assembly and preprocessed `.i` output aren't worth a unit each. clang and gcc are separate toolchain
identities.

## Kotlin and Java

Pinned downloads and binary patches are derivations. Where the JVM backend doesn't cover a build,
Gradle may run as one opaque offline step.
