# Provenance

Some mechanisms put an output in front of a consumer without a Nix sandbox having produced it from
the unit's declared inputs: warm state, reuse through the fingerprint memo, and Shikumi running the
compiler itself. Nix can't tell such an output from a real one, because an input-addressed path is
accepted from whoever registers it first, and a binary cache then hands it to everyone. So every
output carries a provenance, owned by the core, and only built outputs reach a shared cache.

| Provenance | Means |
| --- | --- |
| Built | a sandboxed derivation produced it from its declared inputs |
| Asserted | Shikumi produced or reused it some other way |

What it gives you: [provenance](../capabilities/provenance.md).

## Bindings

An output's bytes prove themselves by their content address. What needs vouching for is the binding:
that this action gave this output. Each row of the action index is one, with where it came from, its
`Origin` in `shikumi-state`, the least worth first:

| Origin | Means |
| --- | --- |
| Asserted | this machine made or reused it some way it can't vouch for |
| Unshown | built by a daemon, sandbox unshown |
| Here | built here, in a sandbox the build itself reported |
| Signed | signed by a key the reading worktree trusts |

A derivation's build is recorded `Here` or `Asserted`, by [what it says of
itself](#what-a-build-says-of-itself). `Unshown` is only in what an older Shikumi recorded, and
nothing records `Signed` yet: signatures are a target.

- **A binding is worth no more than what it was built from.** A build from an asserted input is
  asserted, and so is one that rests on a source-reads match, whatever the match's own record says.
  What no action made takes nothing away: a toolchain, a source or a checked download.
- **A binding never gives way to one worth less.** Between two worth the same, the latest build's
  stands.
- **A record on the same bytes vouches for no binding but its own.** Another action's daemon build
  of the same bytes makes the output's record built. It says nothing of what this action gives, so
  this action's binding stays asserted.
- **A node is worth the least of the outputs it lists.** A build looks each node up once, when every
  output it lists has a record, and remembers what it was worth. The outputs are content-addressed,
  so what a build once showed of one stays true for the rest of the build.

## What a build says of itself

No daemon tells a client whether it sandboxed a build. So every derivation starts with
`shikumi-witness`, a program that looks at what the build can see, prints one line and then becomes
the unit's program. The line is [a contract](contracts.md), and [the
sandbox](sandbox.md#what-a-build-says-of-its-sandbox) says what it looks at and what it can't tell.

An output is built here when all of these hold:

- the daemon says it ran the builder for this request;
- the first line of that build's log says it saw a sandbox and nothing past it;
- no source-reads match stands under it;
- every output it was built from that an action made is itself built here or signed. A node counts
  as the outputs it lists.

Anything less is asserted. An output the daemon substituted or already had is, since no build for
this request says what it could see, and so is one whose build printed no such line. A build warns
once with how many of the outputs it built can't be shared yet, the first one's reason and what ends
it. A unit whose own build vouches for it, over an input that can't be shared, is counted too.

A line in a version this Shikumi doesn't read vouches for nothing, and the reason names both
versions. Only the log's first line is read, so a unit's program that prints the line vouches for
nothing.

A confirmation has the daemon build again what the store already holds. The output is built here on
that build's own line and equal bytes. Where the build can't vouch for itself, the confirmation says
why and changes nothing.

## The rule

An asserted output is local only. It's never pushed to a shared cache, and never re-addressed into a
downstream input that gets pushed, until a sandboxed build confirms its bytes. The push path
enforces that. CI and the push path build cold under the sandbox, so shared caches hold only built
outputs. On a developer machine, asserted outputs are bounded by a periodic cold rebuild of the
units they cover.

An output a sandbox built from an asserted input rests on unconfirmed bytes, so it's recorded
asserted too. Whoever produces an output records it before registering it in the store, since a
valid output without a record is one the push path can't vouch for.

## Reuse through what a unit read

Reuse through the [source-reads index](cutoff.md#the-source-reads-index) is reuse through a
fingerprint memo: the output found stands for the unit's action without a sandbox having run that
action. A build treats such a hit as asserted for that use, whichever executor runs it. Every unit
it builds on the hit, directly or through other units, is recorded asserted, so the push path
refuses it, since a cold build of the same inputs could give the unit, and so its dependents, other
bytes.

The found output's own record stays what its own action earned, and the use isn't kept past the
build. The next build that takes the same hit treats it the same way, and one that finds the unit by
its own action, which a derivation of that action records, needs no hit at all.

## What's current

**Current:** the records and the refusal.

- **Records.** Each output's provenance, the NAR hash it had, the output family it was produced in
  and its non-redistributable mark are a row in [the state
  database](roots-and-state.md#one-owner-for-shared-state), owned by `shikumi-state` in
  `crates/state/`. A record only moves towards built and towards marked, and built bytes vouch for
  an asserted record only in its own family, even when a merge brings them. Re-addressing carries an
  output's record to its content-addressed path.
- **Confirmation.** The engine builds the action that asserted an output as its derivation, in the
  action's own family, and compares the bytes with the record before re-adding them. The same bytes
  make the output built; other bytes leave it asserted and point the action index at the built
  output; an action in another family is refused before anything is built. Other bytes mark nothing:
  a seeded output differs from a cold build by design, so the difference isn't evidence about the
  derivation.

## Reproducibility

A derivation two of whose built runs gave different bytes is marked irreproducible, in the state
database's `reproducibility` table, owned by `shikumi-state`. The mark goes one way: nothing clears
it, not even a later build that matches, since one matching pair of builds says nothing about the
next. Two sources set it:

- a build of the derivation that gives other bytes than an earlier built one, met when its output's
  record or its action index entry already holds the earlier bytes;
- the push's check, which builds each derivation a push rests on a second time, once per state
  database. A derivation whose output is gone is built once more and compared with the bytes its
  action recorded; one whose output is still there is built again by the daemon's check mode, which
  compares the bytes itself. The result is recorded either way, so a derivation proved reproducible
  isn't built a third time.

The check never runs on a build a user waits for. It costs one or two builds of each derivation a
push reaches that no push has checked, so it grows with what's pushed for the first time. The state
database also keeps which derivation gave each output, `gave`, since the action index forgets an
output once a rebuild replaces it, and a dependent may have been built on the older one. Where
several gave one output, it names the first whose binding is worth the most, and that binding is
what the output is worth to what's built from it.

## The push path

The push path, `shikumi-push` in `crates/push/`, is the one way to a shared cache. It walks the
runtime closure of what it pushes and the direct inputs of the derivations that built it. It
refuses, uploading nothing, when a pushed path has no record, when anything it reached is asserted,
or when the cache is public and anything is marked not redistributable.

It goes by the output's record, not its binding's origin. So an output an older Shikumi recorded as
built still goes to a shared cache, though nothing shows its build was sandboxed.

A refusal over asserted outputs names each one under what was pushed, after those it was built from.
Confirming them in that order lifts it, since a confirmation rests on its inputs being confirmed.

It then walks, for each pushed path, the derivations it rests on, through `gave` and each
derivation's inputs. The walk stops at anything Shikumi didn't record, such as a toolchain. It
checks each derivation not yet checked.

A pushed path that rests on a marked derivation, or on one never checked that the store has lost, is
left out, with its closure unless another pushed path needs it. Everything else uploads, and the
push succeeds. What it left out is in its result, each path with the derivation it rests on and why,
so the mark costs a shared cache only what rests on it, and what was left out keeps working locally.
A dependent isn't verified on its own, since nothing records which of a marked derivation's outputs
it was built from; [the capability page](../capabilities/provenance.md#reproducibility) has the
limit.

A path without a record that it only reached, such as a toolchain, passes. It uploads to a local
file binary cache, through the same writer the CLI transport adds sources with; substitution and
signing are targets.

The closure's walk costs one path-info query per level of the closure, one more for the derivations
that built it, and one indexed lookup in the state database per path. The walk of the derivations
under it costs one action-index lookup per path reached, then one validity query and one path-info
query per level. A path the index doesn't hold ends its branch, so that walk grows with the
derivations Shikumi recorded under what's pushed, not with a toolchain's own build graph.
