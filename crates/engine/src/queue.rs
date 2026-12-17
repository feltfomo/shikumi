//! a bounded resource, such as the engine's build slots, granted by priority. this file holds how
//! a grant's promise is kept. docs/architecture/scheduling.md says what it promises and why.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::{Arc, Mutex};

use shikumi_trace::{Chain, Moment, Resource, Trace, UnitName, monotonic_ns};
use tokio::sync::{mpsc, oneshot};

/// what decides who gets a free unit of the resource, in [`Priority::key`]'s order. the order ends
/// on the unit's place in its plan, so equal claims are settled the same way every time.
/// docs/architecture/scheduling.md says what the order promises across builds.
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
    /// the key the heap orders by. the most urgent is the greatest.
    fn key(&self) -> (Reverse<u64>, Stage, u32, Reverse<u32>) {
        (
            Reverse(self.build),
            self.stage,
            self.height,
            Reverse(self.unit),
        )
    }
}

/// where a unit is in its run, by which its claims are ordered within its build before its height.
/// one whose process has exited holds the output its dependents wait for. so its claim on the
/// place to queue that output goes ahead of one for a unit that hasn't started its setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stage {
    /// before its process. that's its setup, and every claim a unit makes until its process exits.
    Starting,
    /// after its process exited, addressing and queueing its output.
    Finishing,
}

/// a unit's hold on one of the engine's bounds, which it gives back and takes again around the work
/// that doesn't need it. docs/architecture/scheduling.md says where, for each bound.
#[derive(Debug)]
pub(crate) struct Taken<'t> {
    claim: Claim<'t>,
    resource: Resource,
    holder: Holder<'t>,
    held: Option<Held<'t, Permit>>,
}

/// a unit's place for unit work. it's held across the work before its process and after it. it's
/// given back while the unit waits for a build slot and while its process runs, and taken again as
/// the process exits, at [`Stage::Finishing`].
pub(crate) type Place<'t> = Taken<'t>;

/// a unit's admission, taken before its place for unit work and given back as its build slot is
/// granted. so the units set up, or setting up, and not yet in a slot are bounded. it's an open
/// place or a lead place, and either is kept until the slot, since nothing takes it back.
pub(crate) type Admission<'t> = Taken<'t>;

impl<'t> Taken<'t> {
    /// takes `resource` through `claim` for `holder`, as [`Claim::take`] does.
    pub(crate) async fn take(
        claim: Claim<'t>,
        resource: Resource,
        chain: &mut Chain,
        holder: Holder<'t>,
    ) -> Self {
        let held = claim.take(resource, chain, holder).await;
        Self {
            claim,
            resource,
            holder,
            held: Some(held),
        }
    }

    /// `permit`, which the run asked for through `claim`'s queue at `asked` and was granted at
    /// `granted`, held for `holder` as [`Taken::take`] would have it. `chain` says it queued.
    pub(crate) fn granted(
        claim: Claim<'t>,
        resource: Resource,
        (permit, asked, granted): (Permit, Moment, Moment),
        chain: &mut Chain,
        holder: Holder<'t>,
    ) -> Self {
        chain.queued(resource, asked, granted);
        let held = permit.held_as(resource);
        Self {
            claim,
            resource,
            holder,
            held: Some(holder.held(permit, held, granted.ns())),
        }
    }

    /// gives the resource back, if it's held.
    pub(crate) fn give_back(&mut self) {
        drop(self.held.take());
    }

    pub(crate) fn is_held(&self) -> bool {
        self.held.is_some()
    }

    /// takes the resource again at `stage`, if it isn't held.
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
        self.held = Some(claim.take(self.resource, chain, self.holder).await);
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
    /// takes one unit for `holder`, waiting as [`Queue::acquire`] does, says on `chain` that it
    /// queued for `resource`, and records the hold once it's given back.
    pub(crate) async fn take<'t>(
        self,
        resource: Resource,
        chain: &mut Chain,
        holder: Holder<'t>,
    ) -> Held<'t, Permit> {
        // read through the trace, so an ask and a grant on one of the build's runtime workers carry
        // its counters.
        let asked = holder.trace.now();
        let permit = self.queue.acquire(self.priority).await;
        let granted = holder.trace.now();
        chain.queued(resource, asked, granted);
        let held = permit.held_as(resource);
        holder.held(permit, held, granted.ns())
    }
}

impl Permit {
    /// what a hold of this permit is recorded as. that's `resource`, or a lead place where it's
    /// one.
    fn held_as(&self, resource: Resource) -> Resource {
        match self.place {
            Kind::Open(_) => resource,
            Kind::Lead => Resource::LeadAdmission,
        }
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
            _held: held,
            holder: self,
            resource,
            granted_ns,
        }
    }
}

/// a bounded resource held for a unit, whose hold goes in the build's trace as it's given back.
/// the hold is what a step that queued for the resource meanwhile waited behind. the hold ends
/// before the resource is given back, since a field is dropped only after its owner's `drop`.
#[derive(Debug)]
pub(crate) struct Held<'t, T> {
    /// never read. dropping it gives the resource back.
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

/// units of a resource, granted by priority. there are open places, and lead places that go only
/// to a waiter more urgent than the line, the least urgent holder of an open place.
#[derive(Debug)]
pub(crate) struct Queue {
    state: Mutex<State>,
    count: usize,
    asked: tokio::sync::Notify,
}

/// one heap of waiters, the free places of each kind and the open places' holders, under the
/// queue's one lock.
#[derive(Debug)]
struct State {
    /// the open places free, by number.
    free: Vec<u32>,
    /// the lead places free.
    free_lead: usize,
    waiting: BinaryHeap<Waiter>,
    /// how many waiters have asked, which orders waiters of equal priority by when they asked.
    asked: u64,
    /// each held open place's holder's line key, by the place's number, so a permit carries only
    /// the number. every ready unit's future holds its permits, and a key in each would grow them
    /// all. a free place has none.
    keys: Vec<Option<Line>>,
    /// the open places' holders by their line key, each with how many hold it. the first is the
    /// line.
    open: BTreeMap<Line, usize>,
    visits: Visits,
    /// the waiters that gave up, taken off the heap under the lock and dropped only once
    /// [`Queue::unlock`] lets it go. a run's channel can hold a permit after its run has gone, the
    /// waiter's sender drops it with the channel, and a permit's drop takes this lock.
    gone: Vec<Waiter>,
}

/// how a holder of an open place stands against a waiter for a lead place. it's the holder's
/// build, the earlier first, then its height. its stage and its place in its plan are left out,
/// so a waiter of equal build and height is never above the line.
/// docs/architecture/scheduling.md, under Admission, says why only the top waiter is compared.
type Line = (Reverse<u64>, u32);

/// which kind of place a permit holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Open(u32),
    Lead,
}

impl Priority {
    fn line(&self) -> Line {
        (Reverse(self.build), self.height)
    }
}

impl State {
    /// takes open place `number` for a holder of key `line`.
    fn hold_open(&mut self, number: u32, line: Line) {
        self.keys[number as usize] = Some(line);
        *self.open.entry(line).or_default() += 1;
    }

    /// puts back the place a permit of `kind` held.
    fn release(&mut self, kind: Kind) {
        match kind {
            Kind::Open(number) => {
                self.free.push(number);
                if let Some(line) = self.keys[number as usize].take()
                    && let std::collections::btree_map::Entry::Occupied(mut held) =
                        self.open.entry(line)
                {
                    *held.get_mut() -= 1;
                    if *held.get() == 0 {
                        held.remove();
                    }
                }
            }
            Kind::Lead => self.free_lead += 1,
        }
    }
}

/// how many waiters the queue's passes have popped, which the tests read to hold a pass to the
/// waiters it has to look at. nothing outside them reads it.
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

/// a waiter's place in priority order, by its priority, then the order it asked in.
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
    grant: Grant,
}

/// where a waiter's permit goes.
#[derive(Debug)]
enum Grant {
    /// to the future that waits for it.
    Waiting(oneshot::Sender<Permit>),
    /// to the run, named by the unit, for a unit whose run asked for it before making its task.
    Run {
        unit: usize,
        to: mpsc::Sender<(usize, Permit)>,
    },
}

impl Grant {
    fn is_closed(&self) -> bool {
        match self {
            Self::Waiting(grant) => grant.is_closed(),
            Self::Run { to, .. } => to.is_closed(),
        }
    }

    /// sends `permit`, or gives it back where its waiter is gone. the run's channel holds a
    /// place for each unit of its plan, and each asks once, so it's never full.
    fn send(self, permit: Permit) -> Result<(), Permit> {
        match self {
            Self::Waiting(grant) => grant.send(permit),
            Self::Run { unit, to } => {
                to.try_send((unit, permit))
                    .map_err(|refused| match refused {
                        mpsc::error::TrySendError::Full((_, permit))
                        | mpsc::error::TrySendError::Closed((_, permit)) => permit,
                    })
            }
        }
    }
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

/// a unit of the resource, given back when it's dropped. a grant is sent to its waiter as the
/// permit itself, so a waiter dropped once granted gives it back as it drops.
#[derive(Debug)]
pub(crate) struct Permit {
    queue: Option<Arc<Queue>>,
    place: Kind,
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(queue) = self.queue.take() {
            let mut state = queue.lock_in_drop();
            state.release(self.place);
            Queue::grant(&queue, &mut state);
            Queue::unlock(state);
        }
    }
}

/// pops the given-up waiters off the top of `heap` into `gone` and says how urgent the first live
/// one is.
fn top(heap: &mut BinaryHeap<Waiter>, visits: &mut Visits, gone: &mut Vec<Waiter>) -> Option<Rank> {
    while let Some(waiter) = heap.peek() {
        if !waiter.grant.is_closed() {
            return Some(waiter.rank);
        }
        gone.extend(heap.pop());
        visits.one();
    }
    None
}

impl Queue {
    /// `count` open places and no lead place.
    pub(crate) fn new(count: usize) -> Arc<Self> {
        Self::with_lead(count, 0)
    }

    /// the admissions of an engine with `slots` build slots: as many open places and as many lead
    /// places, so the units set up and not yet in a slot stay bounded by twice the slots.
    pub(crate) fn admission(slots: usize) -> Arc<Self> {
        Self::with_lead(slots, slots)
    }

    /// `open` open places and `lead` lead places.
    pub(crate) fn with_lead(open: usize, lead: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                // the numbers are taken from the end, so the first place goes first.
                free: (0..u32::try_from(open).expect("a queue's places fit a u32"))
                    .rev()
                    .collect(),
                free_lead: lead,
                waiting: BinaryHeap::new(),
                asked: 0,
                keys: vec![None; open],
                open: BTreeMap::new(),
                visits: Visits::default(),
                gone: Vec::new(),
            }),
            count: open + lead,
            asked: tokio::sync::Notify::new(),
        })
    }

    /// how many units of the resource the queue grants, held and free together.
    pub(crate) fn count(&self) -> usize {
        self.count
    }

    /// the lock. a panic under it means one of the queue's invariants broke, so a later acquire
    /// panics too rather than grant from that state. only the drops recover it, below.
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("no panic holds a queue")
    }

    /// the lock, for a `drop` that gives units back or grants them. those run while a panic
    /// unwinds, where a second panic aborts the process with no cause named. so they take the
    /// state even when a panic under the lock poisoned it. giving units back and granting them
    /// leaves the state no less whole than the panic did.
    fn lock_in_drop(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// a unit of the resource for `priority`, at once if one is free, otherwise once every more
    /// urgent waiter has had one. dropping the future gives up its place.
    async fn acquire(self: &Arc<Self>, priority: Priority) -> Permit {
        // made before the lock, which every grant and release on the queue shares.
        let (grant, granted) = oneshot::channel();
        self.wait(priority, Grant::Waiting(grant));
        granted
            .await
            .expect("a queue lives as long as anything waits on it")
    }

    /// asks for a unit for `unit` of a run, at `priority`, without waiting. its permit goes to
    /// `to` with the unit's number once granted, at once if one is free. a run that drops `to`
    /// gives up every ask it made, and a permit already sent goes back as the channel drops it.
    pub(crate) fn ask_for(
        self: &Arc<Self>,
        priority: Priority,
        unit: usize,
        to: &mpsc::Sender<(usize, Permit)>,
    ) {
        self.wait(
            priority,
            Grant::Run {
                unit,
                to: to.clone(),
            },
        );
    }

    fn wait(self: &Arc<Self>, priority: Priority, grant: Grant) {
        let mut state = self.lock();
        state.asked += 1;
        let rank = Rank {
            priority,
            asked: state.asked,
        };
        state.waiting.push(Waiter { rank, grant });
        Self::grant(self, &mut state);
        Self::unlock(state);
        self.asked.notify_waiters();
    }

    /// lets the lock go, then drops the waiters that gave up while it was held, with whatever
    /// their channels still hold.
    fn unlock(mut state: std::sync::MutexGuard<'_, State>) {
        let gone = std::mem::take(&mut state.gone);
        drop(state);
        drop(gone);
    }

    /// drops every waiter that gave up, so none is left in the heap after its run halted. a grant
    /// pass would pass them over only once each reached the top.
    pub(crate) fn sweep(&self) {
        let mut state = self.lock();
        let (gone, waiting): (Vec<Waiter>, Vec<Waiter>) = std::mem::take(&mut state.waiting)
            .into_vec()
            .into_iter()
            .partition(|waiter| waiter.grant.is_closed());
        state.waiting = waiting.into();
        state.gone.extend(gone);
        Self::unlock(state);
    }

    /// how many asks wait, those that gave up and aren't yet swept included.
    pub(crate) fn waiting(&self) -> usize {
        self.lock().waiting.len()
    }

    /// returns once at least `count` asks wait in this queue and `other` together.
    pub(crate) async fn waited_by_with(&self, other: &Self, count: usize) {
        loop {
            let mut mine = std::pin::pin!(self.asked.notified());
            let mut theirs = std::pin::pin!(other.asked.notified());
            // registered before the counts are read, so an ask between the two still wakes it.
            mine.as_mut().enable();
            theirs.as_mut().enable();
            if self.waiting() + other.waiting() >= count {
                return;
            }
            tokio::select! {
                () = mine => {}
                () = theirs => {}
            }
        }
    }

    /// how many places are free, open and lead together.
    #[cfg(test)]
    pub(crate) fn free(&self) -> usize {
        let state = self.lock();
        state.free.len() + state.free_lead
    }

    /// grants free places to the waiters, most urgent first. an open place goes to the top waiter.
    /// with none open free, a lead place goes to the top waiter only if it's strictly above the
    /// line.
    fn grant(queue: &Arc<Self>, state: &mut State) {
        while let Some(rank) = top(&mut state.waiting, &mut state.visits, &mut state.gone) {
            let line = rank.priority.line();
            let place = if let Some(number) = state.free.pop() {
                state.hold_open(number, line);
                Kind::Open(number)
            } else if state.free_lead > 0
                && state
                    .open
                    .first_key_value()
                    .is_some_and(|(least, _)| line > *least)
            {
                state.free_lead -= 1;
                Kind::Lead
            } else {
                return;
            };
            let waiter = state.waiting.pop().expect("the pass found a waiter");
            state.visits.one();
            let permit = Permit {
                queue: Some(Arc::clone(queue)),
                place,
            };
            // the waiter gave up its place since it was checked. its permit mustn't give the
            // unit back through a lock this pass holds.
            if let Err(mut lost) = waiter.grant.send(permit) {
                lost.queue = None;
                state.release(place);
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
        queue.acquire(priority).await
    }

    // a run's channel can still hold a permit once its run has gone. a slot reserved before the
    // receiver drops is sent into after (tokio 1.54.1, sync/mpsc/bounded.rs, `Permit::send`, which
    // pushes whatever the receiver did). the value stays until the channel's last handle goes
    // (sync/mpsc/chan.rs, `Chan`'s drop). the queue's waiter holds that handle, so the queue
    // dropping the waiter drops the permit, which takes the queue's lock to give its place back.
    // the sweep that drops it returns, rather than waiting on the lock it holds. the deadline only
    // catches a sweep that never returns.
    #[test]
    fn a_waiter_dropped_with_a_permit_in_its_channel_gives_it_back_outside_the_lock() {
        dropped_with_a_permit_in_its_channel(|queue| queue.sweep());
    }

    // the same waiter popped off the heap's top by the grant pass a new ask runs. the new ask is
    // a later build's, so the waiter that gave up is the top the pass pops.
    #[test]
    fn a_waiter_popped_with_a_permit_in_its_channel_gives_it_back_outside_the_lock() {
        dropped_with_a_permit_in_its_channel(|queue| {
            let (to, _from) = mpsc::channel::<(usize, Permit)>(4);
            queue.ask_for(priority(2, 1, 2), 2, &to);
        });
    }

    /// leaves `queue`'s one permit in the closed channel of a waiter only the queue still holds,
    /// then has `drop_it` make the queue drop that waiter, on a thread of its own.
    fn dropped_with_a_permit_in_its_channel(drop_it: impl FnOnce(&Arc<Queue>) + Send + 'static) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let queue = runtime.block_on(async {
            let queue = Queue::new(1);
            let held = one(&queue, priority(1, 1, 0)).await;
            let (to, from) = mpsc::channel::<(usize, Permit)>(4);
            queue.ask_for(priority(1, 1, 1), 1, &to);
            let reserved = to.try_reserve().unwrap();
            drop(from);
            reserved.send((0, held));
            drop(to);
            queue
        });
        let (swept, sweeping) = std::sync::mpsc::channel();
        let sweeper = {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || {
                drop_it(&queue);
                swept.send(()).unwrap();
            })
        };
        assert!(
            sweeping
                .recv_timeout(std::time::Duration::from_secs(30))
                .is_ok(),
            "the queue dropped a waiter whose channel held a permit and waited on its own lock"
        );
        sweeper.join().unwrap();
        assert_eq!(
            (queue.free(), queue.waiting()),
            (1, 0),
            "the permit's place wasn't given back"
        );
    }

    // a free unit goes to the most urgent waiter, whenever it asked. that's the taller unit of the
    // same build, then the shorter, and an earlier build's before a later one's however tall.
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
    // its unit back. no unit is lost either way.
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
        assert_eq!(queue.lock().free.len(), 1);
    }

    // a panic while the queue's lock is held poisons it, and the drops that take the lock then run
    // as a panic unwinds, where a second panic aborts with no cause named. they recover the guard,
    // so a permit given back after such a panic still returns its unit.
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
            queue.lock_in_drop().free.len(),
            1,
            "a unit given back after the panic was lost"
        );
    }

    /// an ask still waiting for its unit.
    type Waiting<'q> = std::pin::Pin<Box<dyn std::future::Future<Output = Permit> + 'q>>;

    /// asks `queue` for one unit of each of `asks`, in order, polling each once. it returns the
    /// permits granted at once, by position, and the waits still pending.
    fn asked<'q>(queue: &'q Arc<Queue>, asks: &[Priority]) -> Vec<Result<Permit, Waiting<'q>>> {
        asks.iter()
            .map(|&priority| {
                let mut waiting: Waiting<'q> = Box::pin(one(queue, priority));
                poll_once(&mut waiting).ok_or(waiting)
            })
            .collect()
    }

    // with two build slots, four leaves of height 1 then a unit of height 9. two leaves take the
    // open places. the other two wait, since a leaf is no more urgent than the line. the tall unit
    // takes a lead place at once.
    #[test]
    fn a_tall_unit_takes_a_lead_place_past_leaves_waiting() {
        let queue = Queue::admission(2);
        let mut asks: Vec<Priority> = (0..4).map(|unit| priority(1, 1, unit)).collect();
        asks.push(priority(1, 9, 4));
        let granted: Vec<bool> = asked(&queue, &asks).iter().map(Result::is_ok).collect();
        assert_eq!(
            granted,
            [true, true, false, false, true],
            "leaves 3 and 4 wait and the tall unit is granted at once"
        );
    }

    // with the open places held by leaves and the lead places free, another leaf of the same
    // height waits. a lead place goes only to a unit strictly above the line.
    #[test]
    fn a_leaf_no_taller_than_the_line_waits_with_lead_places_free() {
        let queue = Queue::admission(2);
        let asks = [priority(1, 1, 0), priority(1, 1, 1), priority(1, 1, 2)];
        let granted: Vec<bool> = asked(&queue, &asks).iter().map(Result::is_ok).collect();
        assert_eq!(granted, [true, true, false]);
    }

    // with three build slots, six leaves then three units of height 9. the three tall units are
    // all granted at once, and leaves 4 to 6 wait.
    #[test]
    fn every_lead_place_goes_to_a_tall_unit_past_the_leaves() {
        let queue = Queue::admission(3);
        let mut asks: Vec<Priority> = (0..6).map(|unit| priority(1, 1, unit)).collect();
        asks.extend((6..9).map(|unit| priority(1, 9, unit)));
        let granted: Vec<bool> = asked(&queue, &asks).iter().map(Result::is_ok).collect();
        assert_eq!(
            granted,
            [true, true, true, false, false, false, true, true, true]
        );
    }

    // with every place held, a taller unit waits, and the holder that gives its place back first
    // lets it in, in that same pass.
    #[test]
    fn a_place_given_back_goes_to_the_taller_waiter_in_its_pass() {
        let queue = Queue::admission(2);
        let asks = [
            priority(1, 1, 0),
            priority(1, 1, 1),
            priority(1, 9, 2),
            priority(1, 9, 3),
            priority(1, 20, 4),
        ];
        let mut asked = asked(&queue, &asks);
        let Some(Err(mut tallest)) = asked.pop() else {
            panic!("the tallest unit was granted with every place held");
        };
        let Some(Ok(last)) = asked.pop() else {
            panic!("the fourth unit wasn't granted");
        };
        drop(last);
        assert!(
            poll_once(&mut tallest).is_some(),
            "the place given back didn't reach the taller waiter"
        );
    }
}
