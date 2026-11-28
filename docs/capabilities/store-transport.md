# The store transport

Shikumi reaches the Nix daemon through the worker protocol or the Nix CLI, locally or over `ssh-ng`,
always as a user the daemon doesn't trust. What needs the machine's admin, it detects and reports.

How it works: [the store transport](../architecture/store-transport.md).

| Capability | Status |
| --- | --- |
| The worker protocol over the daemon's socket and `ssh-ng`, and the CLI | Current |
| Every operation Shikumi relies on working untrusted, on all three implementations | Current |
| Remote cache and builders | Accepted target |

## Transport

Both executors use the worker protocol over the local daemon's socket by default. A build reads the
client's Nix configuration only once a derivation build needs it. What each implementation answers an
untrusted user is on [the testing page](testing.md#what-each-daemon-answers-an-untrusted-user).

## Remote cache and builders

Shikumi pushes to and substitutes from binary caches, and sends builds to remote daemons over
`ssh-ng`, as an untrusted daemon user. Two things need the machine's admin, and Shikumi detects and
reports each when it's missing:

- a Shikumi cache in `trusted-substituters` with its key in `trusted-public-keys`;
- for remote builders, Shikumi's signing key trusted by the remote.
