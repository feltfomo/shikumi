# Where Shikumi runs

Shikumi runs on the three Nix implementations and on Linux, WSL 2 included. It uses only what
CppNix, Determinate Nix and Lix share, runs as a user the daemon doesn't trust, and never changes
the host's Nix.

| Target | Role | Status |
| --- | --- | --- |
| CppNix and Determinate Nix | primary | Accepted target |
| Lix | supported; all three implementations have to work | Accepted target |
| Linux, any distribution | the platform | Accepted target |
| macOS | not a platform for now | Out of scope |
| Native Windows | not a platform; Windows runs Shikumi in WSL 2 | Out of scope |

## Windows through WSL 2

Windows users run Shikumi inside WSL 2, which is a real Linux kernel, so Nix and Shikumi run there
as on any Linux. WSL 2 isn't tested on its own, but what Shikumi relies on there, the kernel's
namespaces, the Nix daemon and the store, is what the Linux tests cover.

Two things matter there:

- Keep the repository in WSL's own filesystem, never under `/mnt/c`, whose file access is too slow
  for a build system.
- Enable systemd in WSL, which Nix's multi-user daemon needs.
