# Provenance

Every output records how it was made, built by a sandboxed derivation or asserted by Shikumi, and
nothing asserted reaches a shared cache until a sandboxed build confirms its bytes. Nothing a
derivation that gives different bytes from one build to the next gave is shared either. An output
can be marked so it's never pushed to a public cache at all.

How it works: [provenance](../architecture/provenance.md).

| Capability | Status |
| --- | --- |
| Provenance records and the push path's refusal | Current |
| Confirmation of asserted outputs by a sandboxed build | Current |
| Non-redistributable marks, refused by the push path | Current |
| Irreproducible derivations marked, and refused by the push path | Current |
| Sharing a marked derivation's dependents, each verified from the input it was built from | Limited, waits on Shikumi's trust layer for outputs that differ per build |
| Pushing to a local binary cache | Current |
| Substitution and signing | Accepted target |

## Built and asserted outputs

Every output is either built by a sandboxed derivation or asserted by Shikumi: warm state,
fingerprint reuse, or Shikumi running the compiler itself. A derivation's build says itself whether
it ran in a sandbox. Where the daemon doesn't sandbox, had the output already or took it from a
binary cache, the output is asserted, and the build warns once, saying why. Asserted outputs are
never pushed to a shared cache until a sandboxed build confirms them.

A push is refused, and nothing uploaded, when:

- a pushed output has no record;
- anything in its closure, or among the inputs of the derivations that built it, is asserted;
- the cache is public and anything is marked not redistributable.

A pushed path that rests on a derivation marked irreproducible, or on one never built twice that's
gone from the store, is left out, and everything else uploads; the push's result names each path it
left out, with the derivation and why.

Where something is asserted, the refusal lists every output to confirm, in the order that works.
Once they're confirmed, the same push goes through.

Pushing goes to a local file binary cache; substitution and signing are targets.

## Reproducibility

A derivation two of whose builds gave different bytes, as one whose build script writes the clock
does, is marked irreproducible for good. A push builds each derivation it rests on a second time,
once, and marks the ones whose bytes differ. A marked unit still builds and works locally, rebuilds
whenever what it reads changes, as under Cargo, and is never shared. When it runs, the build's
result names it and says why it got no cutoff or cache hit, and so does its line in the trace.

Leaving out everything that rests on a marked derivation is the conservative rule: a dependent
built on one run's bytes might be fine to share, but nothing records which input it was built from,
so nothing can verify it. Sharing those dependents waits on Shikumi's trust layer for outputs that
differ per build, and until it exists the push leaves them out, as above.

## Confirmation

An asserted output becomes built when the action that produced it, built as a derivation in its own
output family, gives the bytes its record holds. The daemon builds it again even where it has the
output already. Other bytes leave it asserted, and mark nothing, since a seeded output differs from
a cold build by design; an action in another family is refused before anything builds. An output
family is the flags, incremental mode among them, that decide what bytes a unit's build gives.

## Non-redistributable outputs

An output can be marked so it's never pushed to a public binary cache, such as a third-party jar
whose licence forbids redistribution. The mark is current, recorded beside the output's provenance;
the declarations that set it are targets.
