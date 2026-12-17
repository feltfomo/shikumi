# Derivations and early cutoff

Each language's pipeline is cut into units whose outputs are cached in the Nix store on their own,
and a rebuilt unit whose bytes didn't change stops the rebuild there, on all three Nix
implementations. A one-file edit costs work in proportion to the units it touches.

How it works: [derivations and early cutoff](../architecture/cutoff.md).

| Capability | Status |
| --- | --- |
| Cut points per stage | Accepted target |
| Early cutoff on all three implementations | Accepted target |
| Re-addressing, the mechanism early cutoff rests on | Current |
| Evaluation outside the per-edit loop | Accepted target |
| Third-party dependencies from the lock | Accepted target |
| Rust's registry crates from `Cargo.lock`, as fixed outputs | Current |
| Escape hatches for generated code and build-time plugins | Accepted target |
| Rust's build scripts and proc macros as units | Current |

## Cut points per stage

Each language backend declares the stages of its pipeline where an output can be cached on its own,
the unit of work at each stage, its declared inputs, and the reproducibility flags it needs. Stages
stack.

## Early cutoff

A rebuilt unit whose output is byte-identical stops the rebuild there, on CppNix, Determinate Nix
and Lix alike. Shikumi does this itself by re-adding outputs as content-addressed store paths,
without content-addressed derivations.

Re-addressing, the part early cutoff rests on, is current. Shikumi gives each built output its
content-addressed path and sends bytes only for a path that isn't valid yet. An output that refers
to its own store path is refused, naming the output.

The engine re-addresses every unit a derivation builds, and a unit whose rebuilt output keeps its
bytes stops the rebuild there: its dependents' actions are the ones already built. The conformance
checks prove the cutoff end to end on every implementation.

## Evaluation outside the per-edit loop

A one-file edit costs work proportional to the units it touches, not to the size of the repository.

## Third-party dependencies

Third-party dependencies are fixed-output derivations from the lock, fetched one by one. Rust's are
current: each crates.io crate in `Cargo.lock` downloads by its checksum and is unpacked by a unit. A
git dependency is read from the checkout Cargo made, as a path dependency is.

## Escape hatches

Code generation, Rust build scripts, proc macros, annotation processors and compiler plugins are
declared steps with declared inputs and outputs. A step that can't declare its inputs is marked
impure, runs outside the cache, and is reported as such.

Rust's are current: a build script is compiled and run as two units, its directives reach the crates
Cargo would pass them to, and a proc macro is a unit built for the host.
