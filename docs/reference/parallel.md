# shikumi-parallel

Which call of `shikumi-parallel` to reach for, and how to call it. Every thread, pool job,
deliberate wait and child process a Shikumi process starts goes through this crate. The gate's
`lint-blocking`, `lint-sleeps` and `lint-threads` checks refuse the std, Tokio and Rayon calls it
replaces anywhere else. [The Rust style guide](../guides/rust-style.md#concurrency) says when each
kind of work goes where; this page is the API.

| The work | The call | Runs on |
| --- | --- | --- |
| a CPU-bound batch from async code | `run` | the data-parallel pool |
| dropping something large from async code | `free` | one thread of the data-parallel pool |
| one blocking call from async code | `blocking` | the runtime's blocking pool |
| a blocking job whose handle you keep | `start_blocking` | the runtime's blocking pool |
| blocking work over many items, each waiting on the kernel | `batch::side_by_side` | the runtime's blocking pool |
| async jobs that wait on each other | `batch::tasks` | tasks on the runtime |
| a child process from async code | `process::spawn`, `output`, `status` | the runtime's blocking pool |
| a deliberate wait in async code | `sleep` | the runtime |
| a deliberate wait on a blocking thread | `pause` | the calling thread |
| a thread with a reason not to be on a pool | `thread::dedicated`, `thread::beside` | a named thread of its own |
| the data-parallel pool's size | `limit`, `threads` | |
| a build's runtime | `runtime` | |

Every call that starts a job records the file and line of its caller, so a build's trace names the
call that started each job, wake and wait. The source is
[`crates/parallel/src/`](../../crates/parallel/src/lib.rs).

## The data-parallel pool

`run(work)` starts `work` on Rayon's global pool now and returns a future that waits for it without
holding the caller's thread. `work` parallelizes itself with Rayon's iterators, which the crate
re-exports as `shikumi_parallel::rayon`. An indexed iterator collects in input order, so a result
that's a contract keeps its order. A panic in `work` resumes in the caller. Dropping the future
doesn't stop the work.

```rust
let cached = shikumi_parallel::run(move || {
    rows.into_par_iter()
        .filter(|row| row.stats.hold(&row.copy(&cache)))
        .map(|row| (row.path.clone(), row))
        .collect::<HashMap<_, _>>()
})
.await;
```

Work smaller than `POOL_FROM` bytes of hashing, or its equivalent, costs less than waking a pool
thread, so it runs where it is. `least(each)` gives the fewest items worth splitting for a batch
whose items each cost `each` bytes; pass it to Rayon's `with_min_len`.

`free(value)` drops `value` on one pool thread and returns a future that ends once it's freed.
Freeing what a large build made costs about what making it did, so it doesn't belong on a runtime
worker.

## The pool's size

`limit(cores)` caps the pool at `cores` threads, or at what the machine allows if that's fewer. It
works only before the pool's first use, so a binary calls it first:

```rust
shikumi_parallel::limit(cores)
    .map_err(|error| RustError::Start(format!("the thread pool: {error}")))?;
```

Without it the pool sizes itself from `available_parallelism`, which follows CPU affinity and cgroup
limits. `threads()` says how many threads the pool runs.

## The blocking pool

`blocking(work)` runs one blocking call, such as a file read or a lock taken on disk, on the
runtime's blocking pool and gives back what it returns. The job starts at the future's first poll.

```rust
let text = shikumi_parallel::blocking(move || std::fs::read_to_string(path))
    .await
    .map_err(|e| format!("reading {}: {e}", job.trace.display()))?;
```

`start_blocking(work)` starts the job now and returns its handle, for a caller that maps a failed
job its own way or lets it run on unawaited. `start_blocking_from(site, work)` does the same,
naming a caller's site taken earlier with `#[track_caller]`.

`batch::side_by_side(items, width, place)` runs `place` on each item on the blocking pool, `width`
at once, and returns the results in the items' order. It's for work that waits on the kernel, such
as copies waiting on writeback, which would hold a data-parallel thread that CPU-bound work needs.

## Jobs that wait on each other

`batch::tasks(limit, waits_for, job)` runs `job(i)` as a task for each entry of the graph
`waits_for`, at most `limit` at once, and returns the results in job order. The first error returns
at once, and a cycle is an error.

```rust
shikumi_parallel::batch::tasks(limit, &waits_for, |i| {
    let entry = entries[i]
        .take()
        .expect("the scheduler starts each entry once");
    // ... an async block that writes the entry
})
```

## Child processes

`process::spawn(command, on_drop)` starts a program from async code on the blocking pool. A spawn on
a runtime worker would hold that worker while the program execs. `OnDrop::Kill` kills the child when
it's dropped, and `OnDrop::Leave` doesn't. `process::output(command)` runs it to its end with its
output read, and `process::status(command)` with its pipes closed.

```rust
let output = shikumi_parallel::process::output(command)
    .await
    .map_err(|e| format!("running {}: {e}", backend.shikumi.display()))?;
```

## Deliberate waits

`sleep(duration)` waits on the runtime without holding its thread, and tells the trace where and how
long. A sleep dropped before it ends, as the losing arm of a `select!`, records nothing.

```rust
tokio::select! {
    () = shikumi_parallel::sleep(EVERY) => {}
    () = &mut changed => {}
}
```

`pause(duration)` holds a blocking job's thread, or a thread of Shikumi's own, for `duration`, and
tells the trace the same way. It's what a look between tries waits:

```rust
Err(std::fs::TryLockError::WouldBlock) => shikumi_parallel::pause(LOOK),
```

## Threads of their own

A thread that waits on a pipe, a child or a peer for as long as its owner lives doesn't belong on a
pool. `thread::dedicated(name, work)` starts it as `shikumi-<name>`, counts it, and returns a
`Dedicated` its owner joins. Dropping a `Dedicated` joins it too.

```rust
let watch = shikumi_parallel::thread::dedicated("bench-load", move || {
    // waits on `stopped`, reading the machine's memory between waits
})?;
```

`thread::beside(|scope| ...)` opens a scope whose threads may borrow from the caller and are all
joined before it returns, as std's `thread::scope` does. Start each with `scope.start(name, work)`.
`thread::named(name)` gives a `Spec` that sets a stack size before `dedicated` or `scoped`.

## A build's runtime

`runtime(cores, hooks)` builds the one Tokio runtime of a build: `cores` workers, its blocking
threads started ahead and kept for the runtime's life, and the LIFO slot off.
[The architecture](../architecture/execution.md#the-core) says why the runtime has that shape.
