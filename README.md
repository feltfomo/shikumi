# Shikumi

Shikumi is a build system and project registry that uses the Nix store as its cache. Each language's
compiler pipeline is cut at the stage boundaries where an output can be cached on its own, so an
edit rebuilds only the units it actually changed. The projects in a repository declare themselves
once, and Shikumi derives their dev shells, verbs, hooks, services, formatting and build graph from
those declarations.

Status: `shikumi build` builds a Cargo workspace per crate today, with each unit rebuilt only for
the files it read. Its engine runs a unit in Shikumi's own sandbox for the edit loop or as a
derivation of its own, keeps outputs in a cache of its own, and records where a build's time went.
Projects declare themselves, pick their packages from one catalog and their toolchains from one
owner each, and come out as one validated registry document, which `shikumi registry` prints. The
other languages, the derived dev environment, early cutoff and the remote cache aren't built yet,
and [the capabilities](docs/capabilities/README.md) give each part's status.

The docs start at [docs/README.md](docs/README.md).

Licence: MPL-2.0. The text is in [LICENSE](LICENSE).
