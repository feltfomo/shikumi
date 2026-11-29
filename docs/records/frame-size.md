# The worker store's frame size, measured

How long the worker store's add of one source takes at each frame size, which is why the frame stays
at 64 KiB. The add streams a NAR to the daemon in framed chunks of that size.

## The run

`shikumi-bench store frames`, one invocation per frame size, each adding a fresh NAR of 1 KiB, 64 KiB,
1 MiB, 16 MiB and 256 MiB five times through the worker store against the local daemon, the NAR built
in memory before its timer starts. Each add records its wall, the bench process's CPU and the CPU of
the daemon's cgroup, `system-nix\x2ddaemon.slice`, which counts every connection. Each frame size's
paths were deleted before the next. It ran on a 16-core machine with Lix 2.95.4's daemon, at a load of
3.0 to 3.8.

On that machine the daemon runs at `SCHED_IDLE`, and so does a job its run queue starts with piped
output: `ps -eo cls` in a job started the same way showed the job's process and both `nix-daemon`
processes at `IDL`. The figures hold for that pairing, the client and the daemon both at the idle
class.

## What it took

Medians of five, as `shikumi-bench store frames-read` gives them over the run's output, wall in
milliseconds and the throughput it gives:

| NAR | 1 KiB frames | 16 KiB | 64 KiB | 256 KiB | 1 MiB |
| --- | --- | --- | --- | --- | --- |
| 1 KiB | 2.35 | 0.84 | 0.70 | 3.25 | 3.50 |
| 64 KiB | 1.55 | 0.99 | 1.07 | 1.28 | 1.60 |
| 1 MiB | 5.64 | 4.82 | 5.50 | 5.57 | 5.33 |
| 16 MiB | 66.2 | 65.8 | 65.2 | 61.9 | 63.0 |
| 256 MiB | 1125 (228 MiB/s) | 1009 (254) | 1049 (244) | 989 (259) | 1100 (233) |

From 1 MiB up the daemon's CPU is about the add's whole wall, one core: 1117, 992, 1037, 975 and
1091 ms on the 256 MiB NAR. The bench process takes about a tenth of that. The daemon serves one
connection's add on one core, reading and hashing the NAR as it arrives, so that core bounds the add,
not the frames, and 16 KiB to 256 KiB come out within the spread of five rounds. 1 KiB frames cost about 10% on the largest NAR, and frames of 256 KiB and up
take three to five times as long for a 1 KiB NAR.

64 KiB is within that best band at every size, so it stays.
