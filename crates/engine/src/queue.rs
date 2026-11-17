//! a bounded resource, such as the engine's build slots, granted by priority rather than in the
//! order it was asked for: a free one goes to the waiter whose [`Priority`] is most urgent. a
//! build's units ask as they become ready, so a first-come order hands a slot to whichever ready
//! leaf asked first while the unit heading the longest chain of work behind it waits, and that
//! chain's wait is the build's.
//!
//! a grant travels to its waiter as the permit itself, so a waiter dropped once it was granted
//! drops the permit, which grants the next; one dropped before is passed over.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::sync::{Arc, Mutex};

use shikumi_trace::{Chain, Resource, Trace, UnitName, monotonic_ns};
use tokio::sync::oneshot;

/// what decides who gets a free unit of the resource: the build that asked first, so nothing a
/// later build asks for starves an earlier one; within a build, the unit with the most work still
/// depending on it; and the unit's place in its plan, so equal claims are settled the same way
/// every time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Priority {
    /// the order the asking build started in, among the engine's builds and confirmations.
    pub(crate) build: u64,
    /// the units on the longest chain from the unit to its build's end, itself included.
    pub(crate) height: u32,
    /// the unit's place in its plan.
    pub(crate) unit: u32,
}

impl Priority {
    /// the key the heap orders by: the most urgent is the greatest.
    fn key(&self) -> (Reverse<u64>, u32, Reverse<u32>) {
        (Reverse(self.build), self.height, Reverse(self.unit))
    }
}

impl Ord for Priority {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key().cmp(&other.key())
    }
}

impl PartialOrd for Priority {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// a claim on one of a [`Queue`]'s units with its priority, which whoever runs the work the unit
/// covers takes at the moment that work starts.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Claim<'a> {
    pub(crate) queue: &'a Arc<Queue>,
    pub(crate) priority: Priority,
}

impl Claim<'_> {
    /// takes the unit for `holder`, waiting as [`Queue::acquire`] does, says on `chain` that it
    /// queued for `resource`, and records the hold once the unit is given back.
    pub(crate) async fn take<'t>(
        self,
        resource: Resource,
        chain: &mut Chain,
        holder: Holder<'t>,
    ) -> Held<'t, Permit> {
        let asked = monotonic_ns();
        let permit = self.queue.acquire(self.priority).await;
        let granted = monotonic_ns();
        chain.queued(resource, asked, granted);
        holder.held(permit, resource, granted)
    }
}

/// the unit of a build a bounded resource is held for, and the trace its holds go in.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Holder<'t> {
    pub(crate) trace: &'t Trace,
    pub(crate) unit: &'t UnitName,
}

impl<'t> Holder<'t> {
    /// `held`, granted to the holder at the monotonic-clock reading `granted_ns`.
    pub(crate) fn held<T>(self, held: T, resource: Resource, granted_ns: u64) -> Held<'t, T> {
        Held {
            _held: held,
            holder: self,
            resource,
            granted_ns,
        }
    }
}

/// a bounded resource held for a unit, whose hold goes in the build's trace as it's given back:
/// what a step that queued for the resource meanwhile waited behind. the hold ends before the
/// resource is given back, since a field is dropped only after its owner's `drop`.
#[derive(Debug)]
pub(crate) struct Held<'t, T> {
    /// read by nothing: dropping it gives the resource back.
    _held: T,
    holder: Holder<'t>,
    resource: Resource,
    granted_ns: u64,
}

impl<T> Drop for Held<'_, T> {
    fn drop(&mut self) {
        self.holder.trace.hold(
            self.holder.unit,
            self.resource,
            self.granted_ns,
            monotonic_ns(),
        );
    }
}

/// `count` units of a resource, granted by priority.
#[derive(Debug)]
pub(crate) struct Queue {
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    free: usize,
    waiting: BinaryHeap<Waiter>,
    /// how many waiters have asked, which orders waiters of equal priority by when they asked.
    asked: u64,
}

#[derive(Debug)]
struct Waiter {
    priority: Priority,
    asked: u64,
    grant: oneshot::Sender<Permit>,
}

impl PartialEq for Waiter {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Waiter {}

impl Ord for Waiter {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.asked.cmp(&self.asked))
    }
}

impl PartialOrd for Waiter {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// one unit of the resource, given back when it's dropped.
#[derive(Debug)]
pub(crate) struct Permit {
    queue: Option<Arc<Queue>>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(queue) = self.queue.take() {
            Queue::give_back(queue);
        }
    }
}

impl Queue {
    pub(crate) fn new(count: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                free: count,
                waiting: BinaryHeap::new(),
                asked: 0,
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("no panic holds a queue")
    }

    /// a unit of the resource for `priority`, at once if one is free and nobody waits, otherwise
    /// once every more urgent waiter has had one. dropping the future gives up its place.
    pub(crate) async fn acquire(self: &Arc<Self>, priority: Priority) -> Permit {
        let granted = {
            let mut state = self.lock();
            if state.free > 0 {
                state.free -= 1;
                return Permit {
                    queue: Some(Arc::clone(self)),
                };
            }
            let (grant, granted) = oneshot::channel();
            state.asked += 1;
            let asked = state.asked;
            state.waiting.push(Waiter {
                priority,
                asked,
                grant,
            });
            granted
        };
        granted
            .await
            .expect("a queue lives as long as anything waits on it")
    }

    /// gives a unit back to the most urgent waiter still waiting, or to the free count.
    fn give_back(queue: Arc<Self>) {
        let mut state = queue.lock();
        while let Some(waiter) = state.waiting.pop() {
            let permit = Permit {
                queue: Some(Arc::clone(&queue)),
            };
            match waiter.grant.send(permit) {
                Ok(()) => return,
                // the waiter gave up its place; its permit mustn't give the unit back again.
                Err(mut permit) => drop(permit.queue.take()),
            }
        }
        state.free += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn priority(build: u64, height: u32, unit: u32) -> Priority {
        Priority {
            build,
            height,
            unit,
        }
    }

    // a free unit goes to the most urgent waiter, whenever it asked: the taller unit of the same
    // build, then the shorter, and an earlier build's before a later one's however tall.
    #[test]
    fn a_free_unit_goes_to_the_most_urgent_waiter_not_the_first() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = Queue::new(1);
            let held = queue.acquire(priority(1, 1, 0)).await;
            let order = Arc::new(Mutex::new(Vec::new()));
            let mut waiting = tokio::task::JoinSet::new();
            for (name, priority) in [
                ("leaf", priority(1, 1, 1)),
                ("later build", priority(2, 9, 0)),
                ("chain", priority(1, 5, 2)),
            ] {
                let (queue, order) = (Arc::clone(&queue), Arc::clone(&order));
                waiting.spawn(async move {
                    let permit = queue.acquire(priority).await;
                    order.lock().unwrap().push(name);
                    drop(permit);
                });
                tokio::task::yield_now().await;
            }
            drop(held);
            while waiting.join_next().await.is_some() {}
            assert_eq!(*order.lock().unwrap(), ["chain", "leaf", "later build"]);
        });
    }

    // a waiter that gave up before its grant is passed over, and one dropped once granted gives
    // its unit back: no unit is lost either way.
    #[test]
    fn a_waiter_that_gives_up_loses_no_unit() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = Queue::new(1);
            let held = queue.acquire(priority(1, 1, 0)).await;
            let mut gone = Box::pin(queue.acquire(priority(1, 9, 1)));
            assert!(futures_poll(&mut gone).is_none());
            drop(gone);
            drop(held);
            let again = queue.acquire(priority(1, 1, 2)).await;
            let mut granted = Box::pin(queue.acquire(priority(1, 1, 3)));
            assert!(futures_poll(&mut granted).is_none());
            drop(again);
            drop(granted);
            assert_eq!(queue.lock().free, 1);
        });
    }

    /// polls `future` once.
    fn futures_poll<F: std::future::Future + Unpin>(future: &mut F) -> Option<F::Output> {
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        match std::pin::Pin::new(future).poll(&mut context) {
            std::task::Poll::Ready(output) => Some(output),
            std::task::Poll::Pending => None,
        }
    }
}
