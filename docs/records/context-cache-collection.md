# The context cache's collection, measured

What one collection of a private store cost when a miss ran it before returning, which is why the
collection moved to the upkeep lane. [The context cache's architecture](../architecture/context-cache.md)
says how it runs now.

## The run

A generated repository of 10,000 projects, its cache copied, with misses after one edit each until
the next one crossed the bound of 8 keyed copies; that miss ran under `shikumi-bench cores record`,
with `shikumi registry document --trace`, read by `cores read --trace`, on a 16-core machine at a
load of 5.81 to 7.09, with Lix 2.95.4 as the evaluator. The collector also ran once by hand on a
copy of the same store at `-vvvv`, each log line stamped.

## What it took

| Part | Wall | Cores |
| --- | --- | --- |
| the collector, `nix-store --gc`, deleting the dead copies one path after another | 5.1 s | 0.99 |
| the Lix twin's prune, removing each dead mirrored copy one after another | 6.6 s | 0.99 |
| evicting entries and stat caches, every sweep, forgetting unused sources | 0.001 s each | |

By hand the collector found its roots in 0.22 s and deleted for 5.94 s, 10 store paths and 304.49 MiB,
with no `.links` directory to sweep. The store before the crossing miss held 11 paths and
319,277,244 bytes. The miss that crossed the bound took 19.43 s against about 7 s for one that
didn't, and the rest of its spans matched a normal miss's within hundredths.
