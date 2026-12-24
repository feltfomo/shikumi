# Benchmark harness

`shikumi-bench`, in `bench/`, measures every speed claim Shikumi makes, every candidate's and every
backend's, with the same fixtures, as [the
philosophy](../philosophy.md#speed-is-measured-not-claimed) requires. It's Shikumi's own measurement
tooling, not something a repository uses, so it has these pages rather than a place among [the
capabilities](../capabilities/README.md). Its status is current.

How it works: [the benchmark harness](../architecture/bench.md).

| Part | What it covers |
| --- | --- |
| [Fixtures and records](fixtures.md) | the generated workspace, the checkout and overhead fixtures, the Cargo baseline, the result record and what a run measures |
| [The bar](bar.md) | `bar` against Cargo, its rounds and its clean, the verdict, operation counts and placed directories |
| [Reading a job](readings.md) | `bar late`, `bar structure`, `bar units`, `bar compared` and `perf-stats` over what a job kept |
| [A wait for admission](admission.md) | `bar admission`: what a critical-path wait for admission waited behind, split into parts |
| [The owners' side](owners.md) | `bar owner-work`, `bar seed-waits` and `bar beside`: what the ingest owners kept, the keep a timed build waited on, and what ran beside a long step |
| [The daemon's side](daemon.md) | `bar hold` and `bar owner`: what the Nix daemon did while a build or an owner waited on it |
| [Other measurements](measurements.md) | `backend`, `overhead`, `compare-rustc`, the store's operations and a run's CPU by step |

Its contracts are JSON with schemas tracked in `bench/schema/`:

| Contract | Schema | Version |
| --- | --- | --- |
| Benchmark record | `record.schema.json` | 18.8 |
| Operation counts | `counts.schema.json` | 1.2 |
| Cargo critical path | `cargo-path.schema.json` | 6.0 |
| Overhead fixture graph | `overhead-units.schema.json` | 4.0 |
| Cores record | `cores.schema.json` | 2.10 |
| Session manifest | `session-manifest.schema.json` | 1.0 |

[Contributing](../guides/contributing.md#the-benchmark-harness) has the commands.
