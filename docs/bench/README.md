# Benchmark harness

`shikumi-bench`, in `bench/`, measures every speed claim Shikumi makes, every candidate's and every
backend's, with the same fixtures, as [the philosophy](../philosophy.md#speed-is-measured-not-claimed)
requires. It's Shikumi's own measurement tooling, not something a repository uses, so it has these
pages rather than a place among [the capabilities](../capabilities/README.md). Its status is current.

How it works: [the benchmark harness](../architecture/bench.md).

| Part | What it covers |
| --- | --- |
| [Fixtures and records](fixtures.md) | the generated workspace, the checkout and overhead fixtures, the Cargo baseline, the result record and what a run measures |
| [The bar](bar.md) | `bar` against Cargo, its rounds and its clean, the verdict, operation counts and placed directories |
| [Reading a job](readings.md) | `bar late`, `bar structure`, `bar units`, `bar compared` and `perf-stats` over what a job kept |
| [Other measurements](measurements.md) | `backend`, `overhead`, `compare-rustc`, the store's operations and a run's CPU by step |

Its contracts are JSON with schemas tracked in `bench/schema/`:

| Contract | Schema | Version |
| --- | --- | --- |
| Benchmark record | `record.schema.json` | 17.4 |
| Operation counts | `counts.schema.json` | 1.2 |
| Cargo critical path | `cargo-path.schema.json` | 6.0 |
| Overhead fixture graph | `overhead-units.schema.json` | 4.0 |
| Cores record | `cores.schema.json` | 2.9 |

[Contributing](../guides/contributing.md#the-benchmark-harness) has the commands.
