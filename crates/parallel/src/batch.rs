//! running a batch of jobs a bounded number at once, each starting as soon as every job it waits
//! for has finished, with the results in the batch's order whatever order the jobs finish in.
//! the batch owns its jobs: dropping it aborts them, a blocking one only if it hasn't started.
//! building and walking the order is linear in jobs plus the waits between them.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::panic::{Location, resume_unwind};
use std::task::Context;

use tokio::task::JoinSet;

use crate::NamingWaker;

/// which jobs of a batch wait for which: the one rule for ordering a batch whose items depend on
/// each other, whether it's scheduled as it runs or sent in one stream.
#[derive(Debug)]
pub struct Graph {
    waiting: Vec<usize>,
    dependents: Vec<Vec<usize>>,
}

impl Graph {
    /// `waits_for[i]` lists the jobs job `i` waits for.
    pub fn new(waits_for: &[Vec<usize>]) -> Self {
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); waits_for.len()];
        for (job, inputs) in waits_for.iter().enumerate() {
            for &input in inputs {
                dependents[input].push(job);
            }
        }
        Self {
            waiting: waits_for.iter().map(Vec::len).collect(),
            dependents,
        }
    }

    fn independent(jobs: usize) -> Self {
        Self {
            waiting: vec![0; jobs],
            dependents: vec![Vec::new(); jobs],
        }
    }

    fn ready(&self) -> VecDeque<usize> {
        (0..self.waiting.len())
            .filter(|&job| self.waiting[job] == 0)
            .collect()
    }

    /// marks `job` done and queues every job that was waiting only for it.
    fn finish(&mut self, job: usize, ready: &mut VecDeque<usize>) {
        for &dependent in &self.dependents[job] {
            self.waiting[dependent] -= 1;
            if self.waiting[dependent] == 0 {
                ready.push_back(dependent);
            }
        }
    }

    /// an order in which every job comes after the jobs it waits for, otherwise in input order.
    pub fn order(mut self) -> Result<Vec<usize>, Cycle> {
        let mut ready = self.ready();
        let mut order = Vec::with_capacity(self.waiting.len());
        while let Some(job) = ready.pop_front() {
            order.push(job);
            self.finish(job, &mut ready);
        }
        if order.len() == self.waiting.len() {
            Ok(order)
        } else {
            Err(Cycle)
        }
    }
}

/// a batch whose jobs wait on each other in a cycle, so none of the cycle's can go first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cycle;

impl std::fmt::Display for Cycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the batch's items wait on each other in a cycle")
    }
}

impl std::error::Error for Cycle {}

/// runs `job(i)` as a task of its own for each job of the graph `waits_for` gives, at most
/// `limit` at once, and returns their results in job order. the first error returns at once, and
/// a cycle is an error.
pub async fn tasks<T, E, F, J>(
    limit: NonZeroUsize,
    waits_for: &[Vec<usize>],
    mut job: J,
) -> Result<Vec<T>, E>
where
    T: Send + 'static,
    E: From<Cycle> + Send + 'static,
    F: Future<Output = Result<T, E>> + Send + 'static,
    J: FnMut(usize) -> F,
{
    schedule(
        limit,
        Graph::new(waits_for),
        None,
        |at, running| {
            let future = job(at);
            running.spawn(async move { (at, future.await) });
        },
        |result| result,
    )
    .await
}

/// `place` for each of `items` on the blocking pool, `width` at once, each one's result in
/// `items`' order whatever order they finish in. it's for work that waits on the kernel, such as
/// copies into a tree on disk waiting on its writeback, which held on the data-parallel pool
/// would hold a thread that pool's CPU-bound work needs.
#[track_caller]
pub fn side_by_side<I, T, F>(
    items: Vec<I>,
    width: NonZeroUsize,
    place: F,
) -> impl Future<Output = Vec<T>> + Send + 'static
where
    I: Send + 'static,
    T: Send + 'static,
    F: Fn(I) -> T + Clone + Send + 'static,
{
    let site = Location::caller();
    async move {
        let mut items: Vec<Option<I>> = items.into_iter().map(Some).collect();
        let placed = schedule(
            width,
            Graph::independent(items.len()),
            Some(site),
            move |at, running| {
                let item = items[at].take().expect("the batch starts each item once");
                let place = place.clone();
                running.spawn_blocking(crate::sited(site, crate::Times::handed_now(), move || {
                    (at, place(item))
                }));
            },
            Ok::<T, Cycle>,
        )
        .await;
        placed.expect("a batch of independent items has no cycle")
    }
}

/// the one scheduler both kinds of batch run on: `start` puts job `at` in the set, and `accept`
/// turns what it ended with into its result or the batch's error. a blocking job's result is
/// handed over by a wake on its thread, so the set is polled with a waker naming `site`, the call
/// that started every job of the batch.
async fn schedule<R, T, E>(
    limit: NonZeroUsize,
    mut graph: Graph,
    site: Option<&'static Location<'static>>,
    mut start: impl FnMut(usize, &mut JoinSet<(usize, R)>),
    accept: impl Fn(R) -> Result<T, E>,
) -> Result<Vec<T>, E>
where
    R: Send + 'static,
    E: From<Cycle>,
{
    let mut ready = graph.ready();
    let mut results: Vec<Option<T>> = std::iter::repeat_with(|| None)
        .take(graph.waiting.len())
        .collect();
    let mut running = JoinSet::new();
    let mut naming = site.map(NamingWaker::new);
    loop {
        while running.len() < limit.get() {
            let Some(at) = ready.pop_front() else {
                break;
            };
            start(at, &mut running);
        }
        let joined = std::future::poll_fn(|cx| match &mut naming {
            Some(naming) => running.poll_join_next(&mut Context::from_waker(naming.waker(cx))),
            None => running.poll_join_next(cx),
        })
        .await;
        let Some(joined) = joined else {
            break;
        };
        let (at, ended) = match joined {
            Ok(done) => done,
            Err(error) if error.is_panic() => resume_unwind(error.into_panic()),
            Err(error) => unreachable!("a batch's jobs are never aborted while awaited: {error}"),
        };
        results[at] = Some(accept(ended)?);
        graph.finish(at, &mut ready);
    }
    // a job in a cycle is never ready, so it's the one left without a result.
    results
        .into_iter()
        .map(|result| result.ok_or_else(|| E::from(Cycle)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    const TWO: NonZeroUsize = NonZeroUsize::new(2).unwrap();

    #[derive(Debug, PartialEq)]
    enum Failed {
        Cycle,
        Job(usize),
    }

    impl From<Cycle> for Failed {
        fn from(Cycle: Cycle) -> Self {
            Self::Cycle
        }
    }

    // the early jobs are made to finish last.
    #[test]
    fn results_come_back_in_input_order_whatever_finishes_first() {
        let out = runtime().block_on(tasks(
            TWO,
            &[vec![], vec![], vec![], vec![]],
            |i| async move {
                tokio::time::sleep(std::time::Duration::from_millis(4 - i as u64)).await;
                Ok::<_, Failed>(i)
            },
        ));
        assert_eq!(out, Ok(vec![0, 1, 2, 3]));
        let placed = runtime().block_on(side_by_side((0..8u64).collect(), TWO, |i| {
            std::thread::sleep(std::time::Duration::from_millis(8 - i));
            i * i
        }));
        assert_eq!(placed, (0..8u64).map(|i| i * i).collect::<Vec<_>>());
    }

    // job 1 waits for job 0, and job 2 is unrelated and held until job 1 has started. job 1 has
    // to start while job 2 still runs: grouping jobs into waves would hold it until job 2 ends.
    #[test]
    fn a_job_starts_once_its_own_inputs_finish_not_its_whole_level() {
        let (started, starting) = std::sync::mpsc::channel::<()>();
        let starting = std::sync::Arc::new(std::sync::Mutex::new(Some(starting)));
        let out = runtime().block_on(tasks(
            NonZeroUsize::new(4).unwrap(),
            &[vec![], vec![0], vec![]],
            |job| {
                let started = started.clone();
                let starting = std::sync::Arc::clone(&starting);
                async move {
                    match job {
                        1 => started.send(()).unwrap(),
                        2 => {
                            let starting = starting.lock().unwrap().take().unwrap();
                            crate::blocking(move || starting.recv().unwrap()).await;
                        }
                        _ => {}
                    }
                    Ok::<_, Failed>(job)
                }
            },
        ));
        assert_eq!(out, Ok(vec![0, 1, 2]));
    }

    #[test]
    fn an_order_puts_each_job_after_what_it_waits_for() {
        let order = Graph::new(&[vec![2], vec![], vec![1]]).order().unwrap();
        assert_eq!(order, vec![1, 2, 0]);
    }

    // both a stream ordered up front and a graph scheduled as it runs refuse a cycle the same way,
    // rather than one of them panicking.
    #[test]
    fn a_cycle_is_an_error_whether_ordered_or_run() {
        let cyclic = [vec![1], vec![0], vec![]];
        assert_eq!(Graph::new(&cyclic).order(), Err(Cycle));
        let run = runtime().block_on(tasks(
            TWO,
            &cyclic,
            |job| async move { Ok::<_, Failed>(job) },
        ));
        assert_eq!(run, Err(Failed::Cycle));
    }

    #[test]
    fn the_first_error_ends_the_batch() {
        let run = runtime().block_on(tasks(TWO, &[vec![], vec![]], |job| async move {
            if job == 0 {
                std::future::pending::<()>().await;
            }
            Err::<usize, _>(Failed::Job(job))
        }));
        assert_eq!(run, Err(Failed::Job(1)));
    }

    #[test]
    fn a_panic_in_a_placed_item_reaches_the_caller() {
        let caught = std::panic::catch_unwind(|| {
            runtime().block_on(side_by_side(vec![0u8], TWO, |_| -> u8 {
                panic!("in the item")
            }))
        });
        let panic = caught.unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"in the item"));
    }

    // two at once, the first item finishes only after the second has: they run side by side, and
    // come back in their order, not the order they finished in.
    #[test]
    fn items_are_placed_side_by_side_and_come_back_in_order() {
        let finished =
            std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let placed = runtime.block_on(side_by_side(
            vec![0usize, 1],
            NonZeroUsize::new(2).unwrap(),
            move |item| {
                let (done, signal) = &*finished;
                let mut done = done.lock().unwrap();
                if item == 1 {
                    *done = true;
                    signal.notify_all();
                    return (item, true);
                }
                let (done, waited) = signal
                    .wait_timeout_while(done, std::time::Duration::from_secs(10), |done| !*done)
                    .unwrap();
                drop(done);
                (item, !waited.timed_out())
            },
        ));
        assert_eq!(placed, [(0, true), (1, true)], "{placed:?}");
    }

    // one at a time, items never overlap: the bound is the width the caller gives.
    #[test]
    fn items_are_placed_no_wider_than_the_width() {
        let running = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let at_once = runtime.block_on(side_by_side(
            vec![0usize, 1, 2, 3],
            NonZeroUsize::MIN,
            move |_| {
                let at_once = running.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                std::thread::yield_now();
                running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                at_once
            },
        ));
        assert_eq!(at_once, [1, 1, 1, 1]);
    }
}
