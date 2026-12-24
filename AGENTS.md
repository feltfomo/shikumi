# Working in Shikumi

These are the rules for changing this repository: what it requires of a change, whoever makes it
and with whatever tools. Each points at the page that gives its reasons.

## Read first

- Read [contributing](docs/guides/contributing.md) before any change.
- Read [writing](docs/guides/writing.md) before any doc, and its
  [code comments](docs/guides/writing.md#code-comments) section before any comment. Don't copy a
  comment's shape from the code around it: sort what you write by that section's rules.
- Read the [Rust](docs/guides/rust-style.md) or [Nix](docs/guides/nix-style.md) style guide before
  writing either language.
- Start from [docs/README.md](docs/README.md), the front door of `docs/`, and
  [the philosophy](docs/philosophy.md), the laws behind these rules.

## Where things live

- `docs/` is product documentation: what Shikumi does and how to use it.
- `.runtime/` is ignored by Git. The gate keeps its records there.

## Protected invariants

Relaxing one is a design decision, never something a change does on its own.

- Use only what CppNix, Determinate Nix and Lix share: input-addressed and fixed-output
  derivations, content-addressed store paths and the daemon worker protocol. No content-addressed
  derivations, dynamic derivations, recursive Nix or import-from-derivation.
- Depend on nixpkgs and nix-unit alone on the Nix side. Take crates on the Rust side under
  [contributing's dependency rules](docs/guides/contributing.md#dependencies).
- Never change the host's Nix. Test other implementations in VMs or separate stores.
- Make every machine contract JSON with a published schema, validated in Rust through serde.
- Give each concern one owning component. Remove a superseded path in the change that replaces it.
- Keep repository-specific vocabulary out of Shikumi. A consuming repository fills its extension
  slots from its own declarations.
- Never name, describe or vendor code from a private consumer: this repository is public.
- Measure a claimed speedup on the benchmark fixtures. Never assert one.

## Commits

- Write the subject as `area: message`, lowercase and imperative.
- Write a body, if any, as a blank line then `- ` bullets, one imperative sentence per change.
- Add no attribution trailers.
- Stage files by name, so a commit holds only what its change made.

## Gates

- Run the gate with `nix run .#gate` from the repository root. It builds every check below.
  [Contributing](docs/guides/contributing.md#the-gate) says how it sizes builds, what it keeps and
  what it records.
- The checks read only what Git tracks.
- Build one check alone with `nix build --no-link --print-out-paths .#checks.x86_64-linux.<check>`.
- The same tools run on their own: `cargo nextest run`, `cargo clippy --all-targets`, and
  `git ls-files -z | cargo run -q -p repo-check -- <subcommand>` for each check below that names
  one. The flake's dev shell has all of them.

## The checks

`checks-list` fails when this list and the flake's `checks` differ.

- `format`: `cargo fmt --check` and `nixfmt --check` over the tree.
- `nix-lint`: statix and deadnix over every `.nix` file.
- `clippy`: Clippy on every workspace target, warnings denied.
- `nextest`: the workspace's tests under cargo-nextest, each with a deadline, failing on any write
  outside a scratch home.
- `links`: every relative Markdown link reaches a tracked path and heading. Subcommand `links`.
- `private-names`: no tracked file or path names a protected name. Subcommand `names`; add a name
  with `repo-check digest`, which reads it from stdin.
- `docs-history`: no page under `docs/` outside `docs/records/` carries a date or changelog
  phrasing.
  Subcommand `history`.
- `docs-length`: no page, paragraph or list item under `docs/` runs past the writing guide's
  targets unmarked. Subcommand `length`.
- `width`: no comment or Markdown line runs past 100 columns. Subcommand `width`.
- `lint-comments`: no comment sentence starts with a needless capital, and no comment is a divider.
  Subcommand `comments`.
- `lint-attributes`: no Rust `allow` or `expect` attribute. Subcommand `attributes`.
- `lint-closed-sets`: no hand-written array of every variant outside `closed_set!`. Subcommand
  `closed-sets`.
- `lint-errors`: every `impl Error for` is empty. Subcommand `errors`.
- `lint-test-modules`: a test module in `src/` is named `tests`. Subcommand `test-modules`.
- `lint-pipes`: no pipe ends in a reader that stops early, under pipefail. Subcommand `pipes`.
- `lint-errexit`: no shell function runs where bash ignores `set -e`. Subcommand `errexit`.
- `lint-removal`: no `remove_dir_all` outside `crates/tree`. Subcommand `removal`.
- `lint-spawns`: no `Command::new` in product code outside `crates/descriptors`. Subcommand
  `spawns`.
- `lint-blocking`: no Tokio `spawn_blocking`, `tokio::fs` or `tokio::process` outside
  `crates/parallel`. Subcommand `blocking`.
- `lint-sleeps`: no bare std or Tokio sleep in product code. Subcommand `sleeps`.
- `lint-threads`: no std thread or Rayon pool outside `crates/parallel`. Subcommand `threads`.
- `lint-machine`: the machine's boot and procfs are read only where a binary starts. Subcommand
  `machine`.
- `lint-manifests`: every crate manifest takes the workspace's lints. Subcommand `manifests`.
- `checks-list`: this list names exactly the flake's checks.
- `conformance-cppnix-2-35`, `conformance-determinate-3-24`, `conformance-lix-2-95`,
  `conformance-lix-2-96`: each store path, transport, cutoff and root Shikumi computes matches that
  Nix in VMs of its own. Linux with KVM only.
- `declarations`: the declaration layer's nix-unit tests.
- `registry-no-builds-cppnix-2-35`, `registry-no-builds-determinate-3-24`,
  `registry-no-builds-lix-2-95`, `registry-no-builds-lix-2-96`: each fixture's declarations
  serialize as tracked on that Nix, and every planted reach for a build is refused.
- `registry-cli`: the packaged `shikumi` gives each fixture's tracked document or findings, with its
  exit code.
- `registry-worktrees`: two worktrees of one commit give the same document, and neither changes.
- `lock-merge`: two branches' different toolchain pins merge without a conflict.
- `declarations-reference`: `docs/reference/declarations.md` is what `shikumi registry reference`
  generates.
- `rust-toolchain`: the Rust toolchain package builds, its builder compiled by rustc alone.
- `rust-builder-lock`: the Rust builder's derivation follows libc's lock entry and no other.
- `witness-files`: the derivation of the program every derivation starts with follows its own files
  and no other.
- `dependency-source`: the dependency builds read only the manifests, the lock and the Cargo
  config.

[Testing Shikumi itself](docs/capabilities/testing.md) says what each conformance and registry check
holds, and each check's definition in `flake.nix` or `nix/` says how it's built.
