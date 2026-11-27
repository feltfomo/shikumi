//! a bounded resource, such as the engine's build slots, granted by priority. what a grant
//! promises and why is in docs/explanation/architecture.md, under Early cutoff; this file holds how
//! it's kept.
//!
//! the state is one heap of waiters under one lock. a grant is sent to its waiter as the permit
//! itself, so a waiter dropped once granted gives it back as it drops, and an ask dropped before
//! its grant runs a pass on its way out, since it may have been the waiter that stopped one.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use shikumi_trace::{Chain, Resource, Trace, UnitName, monotonic_ns};
use tokio::sync::oneshot;

/// what decides who gets a free unit of the resource: the build that asked first, then within a
/// build a unit whose process has exited before one that hasn't, then the unit with the most work
/// still depending on it, then the unit's place in its plan, so equal claims are settled the same
/// way every time. within one build and stage that's the critical chain first. across builds it
/// orders only the waiters: an earlier build's waiter is granted before a later build's, but units
/// a build already holds aren't taken back for another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Priority {
    /// the order the asking build started in, among the engine's builds and confirmations.
    pub(crate) build: u64,
    /// where the unit is in its run.
    pub(crate) stage: Stage,
    /// the summed cost of the units on the costliest chain from the unit to its build's end,
    /// itself included, as the build's plan guesses each unit's cost.
    pub(crate) height: u32,
    /// the unit's place in its plan.
    pub(crate) unit: u32,
}

impl Priority {
    /// the key the heap orders by: the most urgent is the greatest.
    fn key(&self) -> (Reverse<u64>, Stage, u32, Reverse<u32>) {
        (
            Reverse(self.build),
            self.stage,
            self.height,
            Reverse(self.unit),
        )
    }
}

/// where a unit is in its run, by which its claims are ordered within its build before its height:
/// one whose process has exited holds the output its dependents wait for, so its claim on the place
/// to queue that output goes ahead of one for a unit that hasn't started its setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stage {
    /// before its process: its setup, and every claim a unit makes until its process exits.
    Starting,
    /// after its process exited: addressing and queueing its output.
    Finishing,
}

/// a unit's place for unit work, as docs/explanation/architecture.md says under Early cutoff: held
/// across the work before its process and after it, given back while it waits for a build slot
/// and while its process runs, and taken again as the process exits, at [`Stage::Finishing`].
#[derive(Debug)]
pub(crate) struct Place<'t> {
    claim: Claim<'t>,
    holder: Holder<'t>,
    held: Option<Held<'t, Permit>>,
}

impl<'t> Place<'t> {
    /// takes the place through `claim` for `holder`, as [`Claim::take`] does.
    pub(crate) async fn take(claim: Claim<'t>, chain: &mut Chain, holder: Holder<'t>) -> Self {
        let held = claim.take(Resource::UnitWork, chain, holder).await;
        Self {
            claim,
            holder,
            held: Some(held),
        }
    }

    /// gives the place back, if it's held.
    pub(crate) fn give_back(&mut self) {
        drop(self.held.take());
    }

    /// takes the place again at `stage`, if it isn't held.
    pub(crate) async fn take_again(&mut self, stage: Stage, chain: &mut Chain) {
        if self.held.is_some() {
            return;
        }
        let claim = Claim {
            priority: Priority {
                stage,
                ..self.claim.priority
            },
            ..self.claim
        };
        self.held = Some(claim.take(Resource::UnitWork, chain, self.holder).await);
    }
}

/// a unit's admission, as docs/explanation/architecture.md says under Early cutoff: taken before
/// its place for unit work, and given back as its process exits, or as its own work ends for a
/// unit that runs none.
#[derive(Debug)]
pub(crate) struct Admission<'t> {
    claim: Claim<'t>,
    holder: Holder<'t>,
    held: Option<Held<'t, Permit>>,
}

impl<'t> Admission<'t> {
    /// takes `units` through `claim` for `holder`, as [`Claim::take_units`] does: more than one
    /// only for a fused pair, whose metadata unit's is shared off before its process starts.
    pub(crate) async fn take(
        claim: Claim<'t>,
        units: NonZeroUsize,
        chain: &mut Chain,
        holder: Holder<'t>,
    ) -> Self {
        let held = claim
            .take_units(units, Resource::Admission, chain, holder)
            .await;
        Self {
            claim,
            holder,
            held: Some(held),
        }
    }

    /// one of the held units, as [`Held::share`] gives it.
    pub(crate) fn share(&mut self) -> Share {
        self.held
            .as_mut()
            .expect("a pair's admission is shared while it's held, before its process")
            .share()
    }

    /// gives the admission back, if it's held.
    pub(crate) fn give_back(&mut self) {
        drop(self.held.take());
    }

    pub(crate) fn is_held(&self) -> bool {
        self.held.is_some()
    }

    /// takes one unit again, if none is held, for a run again after its process exited: a run
    /// again runs alone, so it never needs a pair's two.
    pub(crate) async fn take_again(&mut self, chain: &mut Chain) {
        if self.held.is_none() {
            self.held = Some(
                self.claim
                    .take(Resource::Admission, chain, self.holder)
                    .await,
            );
        }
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

/// a claim on a [`Queue`]'s units with its priority, which whoever runs the work they cover takes
/// at the moment that work starts.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Claim<'a> {
    pub(crate) queue: &'a Arc<Queue>,
    pub(crate) priority: Priority,
}

impl Claim<'_> {
    /// takes one unit for `holder`, as [`Claim::take_units`] does.
    pub(crate) async fn take<'t>(
        self,
        resource: Resource,
        chain: &mut Chain,
        holder: Holder<'t>,
    ) -> Held<'t, Permit> {
        self.take_units(NonZeroUsize::MIN, resource, chain, holder)
            .await
    }

    /// takes `units`, granted together, for `holder`, waiting as [`Queue::acquire`] does, says on
    /// `chain` that it queued for `resource`, and records the hold once it's given back.
    pub(crate) async fn take_units<'t>(
        self,
        units: NonZeroUsize,
        resource: Resource,
        chain: &mut Chain,
        holder: Holder<'t>,
    ) -> Held<'t, Permit> {
        // read through the trace, so an ask and a grant on the build's runtime thread carry its
        // counters.
        let asked = holder.trace.now();
        let permit = self.queue.acquire(self.priority, units).await;
        let granted = holder.trace.now();
        chain.queued(resource, asked, granted);
        holder.held(permit, resource, granted.ns())
    }
}

/// the unit of a build a bounded resource is held for, and the trace its holds go in.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Holder<'t> {
    pub(crate) trace: &'t Arc<Trace>,
    pub(crate) unit: &'t UnitName,
}

impl<'t> Holder<'t> {
    /// `held`, granted to the holder at the monotonic-clock reading `granted_ns`.
    pub(crate) fn held<T>(self, held: T, resource: Resource, granted_ns: u64) -> Held<'t, T> {
        Held {
            held,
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
    /// read only to share part of it: dropping it gives the resource back.
    held: T,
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

impl Held<'_, Permit> {
    /// one of the held units, split off for another unit to hold from this grant on.
    pub(crate) fn share(&mut self) -> Share {
        Share {
            permit: Some(self.held.split()),
            granted_ns: self.granted_ns,
            resource: self.resource,
            trace: Arc::clone(self.holder.trace),
            unit: self.holder.unit.clone(),
        }
    }
}

/// one unit of a grant of several, split off for another unit of the build, and held from that
/// grant on: by that unit once it takes it, and until then by the unit whose grant it came in, so
/// one dropped unused, as a fused pair's metadata unit's is when its codegen unit runs alone,
/// still shows in the trace.
#[derive(Debug)]
pub(crate) struct Share {
    permit: Option<Permit>,
    granted_ns: u64,
    resource: Resource,
    trace: Arc<Trace>,
    unit: UnitName,
}

impl Share {
    /// the unit, handed to `holder`: the unit whose grant it came in held it from that grant until
    /// now, and `holder` holds it from now on.
    pub(crate) fn held<'t>(mut self, holder: Holder<'t>) -> Held<'t, Permit> {
        let permit = self.permit.take().expect("a share is taken once, by value");
        let handed = monotonic_ns();
        self.trace
            .hold(&self.unit, self.resource, self.granted_ns, handed);
        holder.held(permit, self.resource, handed)
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            self.trace
                .hold(&self.unit, self.resource, self.granted_ns, monotonic_ns());
            drop(permit);
        }
    }
}

/// `count` units of a resource, granted by priority.
#[derive(Debug)]
pub(crate) struct Queue {
    count: usize,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    free: usize,
    waiting: BinaryHeap<Waiter>,
    /// how many waiters have asked, which orders waiters of equal priority by when they asked.
    asked: u64,
    visits: Visits,
}

/// how many waiters the queue's passes have popped, which the tests read to hold a pass to the
/// waiters it has to look at; nothing outside them reads it.
#[derive(Debug, Default)]
struct Visits(#[cfg(test)] usize);

impl Visits {
    fn one(&mut self) {
        #[cfg(test)]
        {
            self.0 += 1;
        }
    }
}

/// a waiter's place in priority order: its priority, then the order it asked in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rank {
    priority: Priority,
    asked: u64,
}

impl Ord for Rank {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.asked.cmp(&self.asked))
    }
}

impl PartialOrd for Rank {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug)]
struct Waiter {
    rank: Rank,
    units: usize,
    grant: oneshot::Sender<Permit>,
}

impl PartialEq for Waiter {
    fn eq(&self, other: &Self) -> bool {
        self.rank == other.rank
    }
}

impl Eq for Waiter {}

impl Ord for Waiter {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank.cmp(&other.rank)
    }
}

impl PartialOrd for Waiter {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// units of the resource, given back when it's dropped.
#[derive(Debug)]
pub(crate) struct Permit {
    queue: Option<Arc<Queue>>,
    units: usize,
}

impl Permit {
    /// one of the permit's units, as a permit of its own.
    fn split(&mut self) -> Self {
        assert!(self.units > 1, "a permit of one unit has none to share");
        self.units -= 1;
        Self {
            queue: self.queue.clone(),
            units: 1,
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(queue) = self.queue.take() {
            let mut state = queue.lock_in_drop();
            state.free += self.units;
            Queue::grant(&queue, &mut state);
        }
    }
}

/// an ask still waiting for its grant. dropped first, its waiter's grant is closed, and a pass then
/// passes over it: one asking for more units than were free stopped the pass, so what it held
/// back is granted now rather than at some later release.
struct Asking<'q> {
    queue: &'q Arc<Queue>,
    granted: bool,
}

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        if !self.granted {
            let mut state = self.queue.lock_in_drop();
            Queue::grant(self.queue, &mut state);
        }
    }
}

/// pops the given-up waiters off the top of `heap` and says how urgent the first live one is.
fn top(heap: &mut BinaryHeap<Waiter>, visits: &mut Visits) -> Option<Rank> {
    while let Some(waiter) = heap.peek() {
        if !waiter.grant.is_closed() {
            return Some(waiter.rank);
        }
        heap.pop();
        visits.one();
    }
    None
}

impl Queue {
    pub(crate) fn new(count: usize) -> Arc<Self> {
        Arc::new(Self {
            count,
            state: Mutex::new(State {
                free: count,
                waiting: BinaryHeap::new(),
                asked: 0,
                visits: Visits::default(),
            }),
        })
    }

    /// the lock. a panic under it means one of the queue's invariants broke, so a later acquire
    /// panics too rather than grant from that state; only the drops recover it, below.
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("no panic holds a queue")
    }

    /// the lock, for a `drop` that gives units back or grants them. those run while a panic
    /// unwinds, where a second panic aborts the process with no cause named, so they take the
    /// state even when a panic under the lock poisoned it: giving units back and granting them
    /// leaves the state no less whole than the panic did.
    fn lock_in_drop(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `units` of the resource for `priority`, granted together: at once if they're free and no
    /// waiter they'd pass can be granted, otherwise once every more urgent waiter has had what it
    /// asked for. dropping the future gives up its place.
    async fn acquire(self: &Arc<Self>, priority: Priority, units: NonZeroUsize) -> Permit {
        assert!(
            units.get() <= self.count,
            "{units} units asked of a queue of {}",
            self.count
        );
        // declared before the grant's receiver, so it's dropped after it: the pass it runs then
        // sees the waiter given up.
        let mut asking = Asking {
            queue: self,
            granted: false,
        };
        // made before the lock, which every grant and release on the queue shares.
        let (grant, granted) = oneshot::channel();
        let granted = {
            let mut state = self.lock();
            state.asked += 1;
            let rank = Rank {
                priority,
                asked: state.asked,
            };
            state.waiting.push(Waiter {
                rank,
                units: units.get(),
                grant,
            });
            Self::grant(self, &mut state);
            granted
        };
        let granted = granted
            .await
            .expect("a queue lives as long as anything waits on it");
        asking.granted = true;
        granted
    }

    /// grants the free units to the waiters, most urgent first; the first waiter that asks for
    /// more than are free stops the pass, so no waiter less urgent takes them meanwhile.
    fn grant(queue: &Arc<Self>, state: &mut State) {
        let State {
            free,
            waiting,
            visits,
            ..
        } = state;
        while *free > 0 && top(waiting, visits).is_some() {
            if waiting.peek().expect("the pass found a waiter").units > *free {
                break;
            }
            let waiter = waiting.pop().expect("the pass found a waiter");
            visits.one();
            *free -= waiter.units;
            let permit = Permit {
                queue: Some(Arc::clone(queue)),
                units: waiter.units,
            };
            // the waiter gave up its place since it was checked; its permit mustn't give the
            // units back through a lock this pass holds.
            if let Err(mut lost) = waiter.grant.send(permit) {
                lost.queue = None;
                *free += waiter.units;
            }
        }
    }
}

/// polls `future` once, for a test that holds a grant's order to the queue's own decisions rather
/// than to a runtime's timing.
#[cfg(test)]
pub(crate) fn poll_once<F: std::future::Future + Unpin>(future: &mut F) -> Option<F::Output> {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match std::pin::Pin::new(future).poll(&mut context) {
        std::task::Poll::Ready(output) => Some(output),
        std::task::Poll::Pending => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn priority(build: u64, height: u32, unit: u32) -> Priority {
        Priority {
            build,
            stage: Stage::Starting,
            height,
            unit,
        }
    }

    /// one unit of `queue` for `priority`.
    async fn one(queue: &Arc<Queue>, priority: Priority) -> Permit {
        queue.acquire(priority, NonZeroUsize::MIN).await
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
            let held = one(&queue, priority(1, 1, 0)).await;
            let order = Arc::new(Mutex::new(Vec::new()));
            let mut waiting = tokio::task::JoinSet::new();
            for (name, priority) in [
                ("leaf", priority(1, 1, 1)),
                ("later build", priority(2, 9, 0)),
                ("chain", priority(1, 5, 2)),
            ] {
                let (queue, order) = (Arc::clone(&queue), Arc::clone(&order));
                waiting.spawn(async move {
                    let permit = one(&queue, priority).await;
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
        let queue = Queue::new(1);
        let held = poll_once(&mut Box::pin(one(&queue, priority(1, 1, 0)))).unwrap();
        let mut gone = Box::pin(one(&queue, priority(1, 9, 1)));
        assert!(poll_once(&mut gone).is_none());
        drop(gone);
        drop(held);
        let again = poll_once(&mut Box::pin(one(&queue, priority(1, 1, 2)))).unwrap();
        let mut granted = Box::pin(one(&queue, priority(1, 1, 3)));
        assert!(poll_once(&mut granted).is_none());
        drop(again);
        drop(granted);
        assert_eq!(queue.lock().free, 1);
    }

    // a waiter asking for more units than are free stops the pass, so nobody less urgent passes
    // it; dropped before its grant, it runs a pass as it goes, and the waiter it held back is
    // granted the unit that was free, with no other release in between.
    #[test]
    fn a_waiter_given_up_before_its_grant_lets_the_one_it_held_back_in() {
        let queue = Queue::new(2);
        let held = poll_once(&mut Box::pin(one(&queue, priority(1, 1, 0)))).unwrap();
        let both = NonZeroUsize::new(2).expect("two isn't zero");
        let mut pair = Box::pin(queue.acquire(priority(1, 5, 1), both));
        assert!(poll_once(&mut pair).is_none());
        let mut single = Box::pin(one(&queue, priority(1, 1, 2)));
        assert!(
            poll_once(&mut single).is_none(),
            "a less urgent waiter passed one asking for two"
        );
        drop(pair);
        assert!(
            poll_once(&mut single).is_some(),
            "the free unit stayed idle after the waiter holding it back gave up"
        );
        drop(held);
    }

    // a waiter asking for several units holds none of them until all are free, and nobody less
    // urgent takes one meanwhile, so it can't wait forever behind smaller asks. a queue of two
    // with one held, a waiter asking for both, and a less urgent one asking for one.
    #[test]
    fn a_waiter_asking_for_several_is_granted_them_together_and_never_passed() {
        let queue = Queue::new(2);
        let held = poll_once(&mut Box::pin(one(&queue, priority(1, 1, 0))))
            .expect("a free unit is granted at once");
        let both = NonZeroUsize::new(2).expect("two isn't zero");
        let mut pair = Box::pin(queue.acquire(priority(1, 5, 1), both));
        assert!(
            poll_once(&mut pair).is_none(),
            "two units were granted with one free"
        );
        let mut single = Box::pin(one(&queue, priority(1, 1, 2)));
        assert!(
            poll_once(&mut single).is_none(),
            "a less urgent waiter took a unit a more urgent one asking for two needs"
        );
        drop(held);
        let pair = poll_once(&mut pair).expect("both units went to the waiter that asked for two");
        assert_eq!(pair.units, 2);
        assert!(poll_once(&mut single).is_none());
        drop(pair);
        assert!(
            poll_once(&mut single).is_some(),
            "a grant of two given back didn't grant the next waiter"
        );
    }

    // a panic while the queue's lock is held poisons it, and the drops that take the lock then run
    // as a panic unwinds, where a second panic aborts with no cause named. they recover the guard:
    // a permit and an ask given up before its grant both run after such a panic.
    #[test]
    fn a_panic_under_the_queue_s_lock_leaves_its_drops_working() {
        let queue = Queue::new(1);
        let held = poll_once(&mut Box::pin(one(&queue, priority(1, 1, 0)))).unwrap();
        let mut asking = Box::pin(one(&queue, priority(1, 1, 1)));
        assert!(poll_once(&mut asking).is_none());
        let poisoner = Arc::clone(&queue);
        let poisoned = std::thread::spawn(move || {
            let _state = poisoner.lock();
            panic!("a panic under the queue's lock, on purpose");
        })
        .join();
        assert!(poisoned.is_err() && queue.state.is_poisoned());
        drop(asking);
        drop(held);
        assert_eq!(
            queue.lock_in_drop().free,
            1,
            "a unit given back after the panic was lost"
        );
    }

    // a fused pair's metadata unit's share, dropped unused, still shows in the trace: as a hold
    // of the codegen unit's, whose grant it came in, from that grant.
    #[test]
    fn a_share_dropped_unused_stays_on_the_codegen_unit_s_line() {
        let queue = Queue::new(2);
        let trace = Arc::new(Trace::start());
        let unit = UnitName::new("code").unwrap();
        let holder = Holder {
            trace: &trace,
            unit: &unit,
        };
        let both = NonZeroUsize::new(2).expect("two isn't zero");
        let mut admitted = poll_once(&mut Box::pin(
            Claim {
                queue: &queue,
                priority: priority(1, 1, 0),
            }
            .take_units(both, Resource::Admission, &mut Chain::start(), holder),
        ))
        .expect("two free units are granted at once");
        let share = admitted.share();
        drop(share);
        drop(admitted);
        // a unit's holds go out on its outcome's line.
        trace.unit(&unit, shikumi_trace::Outcome::Reused);
        let finished = trace.finish().unwrap();
        let mut bytes = Vec::new();
        finished.write(&mut bytes).unwrap();
        let holds: Vec<_> = shikumi_trace::read(std::str::from_utf8(&bytes).unwrap())
            .unwrap()
            .into_iter()
            .filter_map(|line| match line {
                shikumi_trace::Line::Unit(line) if line.unit.as_str() == "code" => Some(line.holds),
                _ => None,
            })
            .flatten()
            .filter(|hold| hold.resource == Resource::Admission)
            .collect();
        assert_eq!(
            holds.len(),
            2,
            "a share dropped unused left no hold: {holds:?}"
        );
        assert_eq!(holds[0].start_ns, holds[1].start_ns);
        assert_eq!(queue.lock().free, 2);
    }
}
