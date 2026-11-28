# Provenance

Every output records how it was made, built by a sandboxed derivation or asserted by Shikumi, and
nothing asserted reaches a shared cache until a sandboxed build confirms its bytes. An output can be
marked so it's never pushed to a public cache at all.

How it works: [provenance](../architecture/provenance.md).

| Capability | Status |
| --- | --- |
| Provenance records and the push path's refusal | Current |
| Confirmation of asserted outputs by a sandboxed build | Current |
| Non-redistributable marks, refused by the push path | Current |
| Pushing to a local binary cache | Current |
| Substitution and signing | Accepted target |

## Built and asserted outputs

Every output is either built by a sandboxed derivation or asserted by Shikumi: warm state,
fingerprint reuse, or Shikumi running the compiler itself. Asserted outputs are never pushed to a
shared cache until a sandboxed build confirms them.

A push is refused, and nothing uploaded, when:

- a pushed output has no record;
- anything in its closure, or among the inputs of the derivations that built it, is asserted;
- the cache is public and anything is marked.

Pushing goes to a local file binary cache; substitution and signing are targets.

## Confirmation

An asserted output becomes built when the action that produced it, built as a derivation in its own
output family, gives the bytes its record holds. Other bytes leave it asserted; an action in another
family is refused before anything builds. An output family is the flags, incremental mode among
them, that decide what bytes a unit's build gives.

## Non-redistributable outputs

An output can be marked so it's never pushed to a public binary cache, such as a third-party jar whose
licence forbids redistribution. The mark is current, recorded beside the output's provenance; the
declarations that set it are targets.
