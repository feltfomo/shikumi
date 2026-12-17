# The daemon's side of a job

Two readings name what the Nix daemon did while Shikumi waited on it, from a job's system-wide
captures on the monotonic clock. Each counts the samples of the daemon's processes, by name, inside
its windows and nowhere else, by the innermost kernel frames each sample stopped in. A switch
capture records each switch off a CPU and not the switch back, so a switch is counted, not timed.

## Over a build's hold

`shikumi-bench bar hold --records … --traces … --cpu … --switches …` reads each timed Shikumi
build's `hold` step from its kept trace: the one call that asks the daemon to hold the build's store
paths. For each one it prints the step's length, the daemon's time on its CPU from the cpu-clock
capture, one period a sample, by kernel stack or in the program, and its switches off its CPU by
kernel stack. What's left of the step is printed as a remainder, off the daemon's CPU or between its
samples. The daemon runs a process per connection, so when its samples stand for more time than the
step, the line says so and gives no remainder.

## Over an owner's adds

`shikumi-bench bar owner --extra … --switches …` takes its windows from the observer's `daemoncpu`
lines, one for each `shikumi ingest --wait`, and prints the daemon's switches off its CPU across all
of them by kernel stack, with each one's share, then each round's three commonest.
