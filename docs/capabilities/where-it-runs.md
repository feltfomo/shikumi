# Where Shikumi runs

Shikumi runs on the three Nix implementations and on Linux and Apple silicon macOS. It uses only what
CppNix, Determinate Nix and Lix share, runs as a user the daemon doesn't trust, and never changes the
host's Nix.

| Target | Role | Status |
| --- | --- | --- |
| CppNix and Determinate Nix | primary | Accepted target |
| Lix | supported; all three implementations have to work | Accepted target |
| Linux, any distribution | target platform | Accepted target |
| macOS on Apple silicon | target platform, unverified until a test machine exists | Accepted target |
| macOS on Intel | not a platform | Out of scope |
| Native Windows | not a platform; Windows runs Shikumi in WSL 2 | Out of scope |

## Intel macOS

Intel macOS is out because the pinned nixpkgs doesn't build for it, and Shikumi's Nix side depends
on that nixpkgs alone.

## Windows through WSL 2

Windows users run Shikumi inside WSL 2, which is a real Linux kernel, so Nix and Shikumi run there as
on any Linux. WSL 2 isn't tested on its own, but what Shikumi relies on there, the kernel's
namespaces, the Nix daemon and the store, is what the Linux tests cover.

Two things matter there:

- Keep the repository in WSL's own filesystem, never under `/mnt/c`, whose file access is too slow
  for a build system.
- Enable systemd in WSL, which Nix's multi-user daemon needs.
