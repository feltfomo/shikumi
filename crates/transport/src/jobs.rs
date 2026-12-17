//! bounded concurrent jobs owned by the call that starts them, shared by both transports. CLI
//! invocations and daemon connections alike run on shikumi-parallel's batches, so neither
//! transport keeps its own scheduler.

use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::task::Poll;

use crate::TransportError;

/// runs the jobs, each a task of its own, with at most `limit` in flight, and returns their
/// results in input order, or the first error at once. dropping the future aborts the rest, and
/// their processes die with them.
pub(crate) async fn run_all<T, F>(
    limit: NonZeroUsize,
    jobs: Vec<F>,
) -> Result<Vec<T>, TransportError>
where
    T: Send + 'static,
    F: Future<Output = Result<T, TransportError>> + Send + 'static,
{
    let independent = vec![Vec::new(); jobs.len()];
    let mut jobs: Vec<Option<F>> = jobs.into_iter().map(Some).collect();
    shikumi_parallel::batch::tasks(limit, &independent, |index| {
        jobs[index]
            .take()
            .expect("the scheduler starts each job once")
    })
    .await
}

/// polls every future in the calling task until all have finished, and returns their results in
/// input order, or the first error at once. nothing is spawned, so the futures may borrow from the
/// caller. each wake polls every unfinished one, which is cheap for the handful a caller splits a
/// batch into.
pub(crate) async fn join_all<T, F>(futures: Vec<F>) -> Result<Vec<T>, TransportError>
where
    F: Future<Output = Result<T, TransportError>>,
{
    let mut pending: Vec<Option<Pin<Box<F>>>> = futures
        .into_iter()
        .map(|future| Some(Box::pin(future)))
        .collect();
    let mut results: Vec<Option<T>> = (0..pending.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut unfinished = false;
        for (slot, result) in pending.iter_mut().zip(&mut results) {
            let Some(future) = slot else {
                continue;
            };
            match future.as_mut().poll(cx) {
                Poll::Ready(Ok(value)) => {
                    *result = Some(value);
                    *slot = None;
                }
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => unfinished = true,
            }
        }
        if unfinished {
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    })
    .await?;
    Ok(results
        .into_iter()
        .map(|result| result.expect("every future finished"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined_futures_keep_input_order_and_fail_on_the_first_error() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let futures: Vec<_> = (0..4u64)
            .map(|i| async move {
                tokio::time::sleep(std::time::Duration::from_millis(4 - i)).await;
                Ok(i)
            })
            .collect();
        assert_eq!(
            runtime.block_on(join_all(futures)).unwrap(),
            vec![0, 1, 2, 3]
        );
        let failing = vec![
            Box::pin(std::future::pending::<Result<u64, TransportError>>())
                as Pin<Box<dyn Future<Output = Result<u64, TransportError>>>>,
            Box::pin(async { Err(TransportError::Unsupported("no".to_owned())) }),
        ];
        assert!(runtime.block_on(join_all(failing)).is_err());
    }
}
