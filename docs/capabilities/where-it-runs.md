# Where Shikumi runs

Shikumi runs on the three Nix implementations, on Linux. It uses only what CppNix, Determinate Nix
and Lix share, runs as a user the daemon doesn't trust, and never changes the host's Nix. WSL 2 is a
Linux kernel, but Shikumi hasn't been run there, so its status there is unverified.

| Target | Role | Status |
| --- | --- | --- |
| CppNix and Determinate Nix | primary | Accepted target |
| Lix | supported; all three implementations have to work | Accepted target |
| Linux, a multi-user install with a daemon | the platform | Current on Fedora 45; limited on Debian 13, Arch Linux and Ubuntu 26.04, as below |
| Linux, a single-user install | supported, with no daemon | Limited: builds fail without the daemon's socket, as below |
| WSL 2 | Windows users' Linux | Unverified |
| macOS | not a platform for now | Out of scope |
| Native Windows | not a platform; Windows runs Shikumi in WSL 2 | Out of scope |

## Windows through WSL 2

Status: unverified. WSL 2 is a real Linux kernel, so Nix runs there as on Linux, but no machine of
[the platform matrix](testing.md#the-platform-matrix) is WSL 2, and distributions have been shown to
differ in exactly what Shikumi relies on: the kernel's user namespaces, the daemon and the store's
mounts. A machine that runs the matrix's checks inside WSL 2 would verify it.

Two things matter there:

- Keep the repository in WSL's own filesystem, never under `/mnt/c`, whose file access is too slow
  for a build system.
- Enable systemd in WSL, which Nix's multi-user daemon needs.

## What each distribution shows

[The platform matrix](testing.md#the-platform-matrix) runs Shikumi on each of these with Nix
installed the way their users install it. What each machine showed is recorded here, with the
versions it ran.

| Distribution | Install route | Nix | The daemon serves a connection with | Owned sandbox | Status |
| --- | --- | --- | --- | --- | --- |
| Ubuntu 26.04 LTS | Lix's installer | Lix 2.95.1 | a process started for each | can't start: AppArmor restricts user namespaces | Limited |
| Ubuntu 26.04 LTS | upstream's, single-user | Nix 2.36.1 | no daemon | can't start: AppArmor restricts user namespaces | Limited |
| Debian 13 | upstream's, multi-user, `/nix` on its own filesystem and the root read-only | Nix 2.36.1 | a process started for each, `nix-daemon.worker-<pid>` | starts | Limited |
| Fedora 45 | Determinate's installer | Determinate Nix 3.25.0 | the listening daemon forked for each | starts, under SELinux enforcing | Current, with the no-op limit below |
| Arch Linux, a dated Archive snapshot | pacman's `nix` | Nix 2.36.0 | a process started for each | starts | Limited |

## Limitations

Each is a known defect of Shikumi, with the component that owns it and what Shikumi does until it's
fixed.

| Limitation | Where it showed | Owner | What Shikumi does until then |
| --- | --- | --- | --- |
| A worktree moved after its build isn't rooted again from its new place: a generation write that writes only files never registers the root again | every machine whose no-op ran; seen on Arch and Ubuntu with Lix | the worktree's roots | the build succeeds, and the daemon's registration still names the old link |
| A no-op build records a connection to the daemon whenever the daemon's greeting arrives before the build ends, since every build opens its connections at its start | Debian and Fedora | the engine's no-op path | the no-op takes no full path and builds nothing, but its trace counts the connection |
| Without a daemon, `shikumi build` fails on the missing socket | Ubuntu, single-user | the store transport | the build fails, naming the socket |
| Where AppArmor restricts unprivileged user namespaces, the owned sandbox can't start | Ubuntu | the owned sandbox | every unit builds as a derivation, slower, and Shikumi says which restriction stopped it and how an administrator lifts it |
| Under that fallback, a Rust build ends on a missing sessions directory in its linking case, and hands back no compiler warnings | Ubuntu with Lix | the Rust backend | the build fails, naming the directory; warnings aren't shown |
| Where Nix builds without its own sandbox, a derivation's builder finds no `/build` | Ubuntu, single-user | the engine's derivation executor | the unit's build fails |
| Over `ssh-ng` to a single-user install, the far side's `nix-daemon` isn't on the PATH its shell gets | Ubuntu, single-user | the store transport | the connection fails with an early end of file |
| A single-user install's user is trusted, and what Shikumi claims for an untrusted user isn't checked there | Ubuntu, single-user | the conformance harness's trust check | the harness reports the user as trusted, and fails its untrusted check |
| On CppNix 2.36, the memory root can't name the daemon process that served a build, since each connection is served by `nix-daemon.worker-<pid>` | Debian and Arch | the store transport's reading of a served process | the memory root's check of the serving process fails, naming none |
| The registry's checks that build a control derivation need Nix's own sandbox, which AppArmor's restriction stops in a diverted store | Ubuntu | the registry's checks | that check fails; every other registry check runs |

Upstream's installer, with `/nix` on its own filesystem, links the daemon's units from `/etc` into
`/nix`, which isn't mounted when systemd loads its units at boot, so the daemon doesn't start until
the units are copied in. Arch's `nix` package makes no `nix-users` group, and its daemon serves
every user.

## Fedora CoreOS

Status: unverified. Nix doesn't install on Fedora CoreOS 45 by any of the three routes. Lix's
installer 3.95.0 and Determinate's 3.25.0 both take their ostree route and fail starting
`nix.mount`, because the composefs root refuses their `chattr` on `/`. Upstream Nix 2.36.1's
scripts have no ostree route.

Fedora CoreOS isn't in the matrix while no installer sets Nix up on its composefs root, and it comes
back when one does. Other ostree distributions, such as Silverblue, share that base and weren't
tried, so their status is unverified.
