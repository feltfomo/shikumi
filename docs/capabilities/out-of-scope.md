# Out of scope

What Shikumi deliberately doesn't do, so none of it is reintroduced without a ruling.

| Excluded | Why |
| --- | --- |
| Shipping a patched compiler | Shikumi works on unmodified toolchains, using their internals only from outside |
| Reimplementing the Nix evaluator | the host's evaluator is the only one that reads a repository's Nix |
| Content-addressed derivations, dynamic derivations, recursive Nix, import-from-derivation | not shared by all three Nix implementations |
| Native Windows | Windows runs Shikumi inside WSL 2, as Linux |
| macOS on Apple silicon | not supported for now: Shikumi runs on Linux only |
| Intel macOS | the pinned nixpkgs doesn't build for it |
| Repository-specific tools: doc tools, docs layouts, scratch policies, licence-header rules, leases | they're declarations a repository makes |
| Depending on an external run queue | a lease, if Shikumi needs one, is its own concept |
