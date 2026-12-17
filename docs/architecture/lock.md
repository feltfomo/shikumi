# The lock

`shikumi.lock/` at a repository's root holds every input Shikumi fetches, by hash. It's owned by the
`shikumi-lock` crate, and the producer reads it as Git tracks it. It's current.

What it gives you: [the lock](../capabilities/lock.md).

- **Layout.** `lock.json` names the contract and its version. Every other file is a shard holding
  the entries of one package of one ecosystem, `<ecosystem>/<package>.jsonl`, one JSON object per
  line, sorted. Two changes to different packages touch different files, so they merge without a
  conflict, and each line is one artifact a person finds with grep.
- **Entries.** An entry is tagged with its ecosystem, a closed set, and has that ecosystem's shape.
  The one ecosystem is `toolchain`: nixpkgs and nix-unit, each a tarball URL and its unpacked tree's
  NAR hash. An ecosystem added later is a new tag with a shape of its own and leaves every existing
  line as it is. Every line has to be written exactly as Shikumi writes it, so a lock has one
  spelling.
- **Writing.** `shikumi lock pin` writes a toolchain source's entry, fetching the tarball with the
  host's `nix-prefetch-url` to hash it unless the hash is given. Each file is written whole and
  renamed into place.
- **Reading.** A repository with no lock, or a lock that doesn't read, is refused before anything is
  evaluated, naming the file and line. The producer needs nixpkgs pinned; nix-unit is optional.
- **Cost.** Reading is linear in the entries, one pass over the tracked lock files.

The lock's nixpkgs enters every evaluation by its NAR hash, as
[the context cache](context-cache.md#no-flake-entry) says.
