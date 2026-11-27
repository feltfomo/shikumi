//! a bounded resource, such as the engine's build slots, granted by priority, and the [`Gate`]s a
//! grant can wait on beside its free units. what a grant promises and why, a gate's included, is
//! in docs/explanation/architecture.md, under Early cutoff; this file holds how it's kept.
//!
//! the state is one heap of ungated waiters and a heap per gate, in a slab whose slots carry a
//! generation, all under one lock. a grant is sent to its waiter as the permit itself, so a waiter
//! dropped once granted gives it back as it drops, and an ask dropped before its grant runs a pass
//! on its way out, since it may have been the waiter that stopped one.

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
/// orders only the waiters: an earlier build's waiter its gate lets in is granted before a later
/// build's, but units a build already holds, such as admissions its units keep while their gate is
/// closed, aren't taken back for another.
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
    claim: GatedClaim<'t>,
    holder: Holder<'t>,
    held: Option<Held<'t, Permit>>,
}

impl<'t> Place<'t> {
    /// takes the place through `claim` for `holder`, as [`GatedClaim::take`] does.
    pub(crate) async fn take(claim: GatedClaim<'t>, chain: &mut Chain, holder: Holder<'t>) -> Self {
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

    /// takes the place again at `stage`, if it isn't held. at [`Stage::Starting`] it's gated as
    /// its first take was; at [`Stage::Finishing`] it isn't, since the gate holds back new work
    /// while the build's outputs wait for room, and a unit whose process has exited has its output
    /// already: holding it back from queueing would only keep that output from the adder.
    pub(crate) async fn take_again(&mut self, stage: Stage, chain: &mut Chain) {
        if self.held.is_some() {
            return;
        }
        let priority = Priority {
            stage,
            ..self.claim.priority
        };
        let held = match stage {
            Stage::Starting => {
                let claim = GatedClaim {
                    priority,
                    ..self.claim
                };
                claim.take(Resource::UnitWork, chain, self.holder).await
            }
            Stage::Finishing => {
                let claim = Claim {
                    queue: &self.claim.gate.queue,
                    priority,
                };
                claim.take(Resource::UnitWork, chain, self.holder).await
            }
        };
        self.held = Some(held);
    }
}

/// a unit's admission, as docs/explanation/architecture.md says under Early cutoff: taken before
/// its place for unit work, and given back as its process exits, or as its own work ends for a
/// unit that runs none, so an output waiting for the build's room holds none of it.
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
        take(
            self.queue,
            self.priority,
            units,
            None,
            resource,
            chain,
            holder,
        )
        .await
    }
}

/// a claim on one unit of a gate's queue, granted only while the gate is open, made through the
/// gate so it can't name another queue's.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GatedClaim<'a> {
    gate: &'a Gate,
    priority: Priority,
    /// what a wait the gate causes is charged to.
    charged: Resource,
}

impl GatedClaim<'_> {
    /// takes one unit for `holder`, as [`Claim::take`] does. a wait the gate held back is
    /// charged to the gate's resource from the moment a unit was free for the waiter while the
    /// gate was closed, as docs/explanation/architecture.md says under Early cutoff.
    pub(crate) async fn take<'t>(
        self,
        resource: Resource,
        chain: &mut Chain,
        holder: Holder<'t>,
    ) -> Held<'t, Permit> {
        take(
            &self.gate.queue,
            self.priority,
            NonZeroUsize::MIN,
            Some((self.gate.key, self.charged)),
            resource,
            chain,
            holder,
        )
        .await
    }
}

async fn take<'t>(
    queue: &Arc<Queue>,
    priority: Priority,
    units: NonZeroUsize,
    gate: Option<(GateKey, Resource)>,
    resource: Resource,
    chain: &mut Chain,
    holder: Holder<'t>,
) -> Held<'t, Permit> {
    // read through the trace, so an ask and a grant on the build's runtime thread carry its
    // counters; the moment a unit was held back for is a bare reading, made by whoever freed it.
    let asked = holder.trace.now();
    let Granted { permit, held_back } = queue
        .acquire(priority, units, gate.map(|(key, _)| key))
        .await;
    let granted = holder.trace.now();
    match held_back.zip(gate) {
        Some((held_back, (_, charged))) => {
            chain.queued(resource, asked, held_back);
            chain.queued(charged, held_back, granted);
        }
        None => chain.queued(resource, asked, granted),
    }
    holder.held(permit, resource, granted.ns())
}

/// a bound on one queue's grants beside its free units, as docs/explanation/architecture.md says
/// under Early cutoff: a handle on its slot in the queue's state, which holds its count and its
/// waiters' heap, so both change only under the queue's lock.
#[derive(Debug)]
pub(crate) struct Gate {
    queue: Arc<Queue>,
    key: GateKey,
}

impl Gate {
    /// a gate on `queue`'s grants, open while its count is under `limit`.
    pub(crate) fn new(queue: &Arc<Queue>, limit: u64) -> Self {
        let mut state = queue.lock();
        let opened = GateState {
            count: 0,
            limit,
            waiting: BinaryHeap::new(),
            held: Vec::new(),
            joined: false,
            least: None,
        };
        let slot = match state.vacant.pop() {
            Some(slot) => slot,
            None => {
                state.gates.push(Slot {
                    generation: 0,
                    gate: None,
                });
                state.gates.len() - 1
            }
        };
        let entry = &mut state.gates[slot];
        entry.gate = Some(opened);
        let key = GateKey {
            slot,
            generation: entry.generation,
        };
        drop(state);
        Self {
            queue: Arc::clone(queue),
            key,
        }
    }

    /// a claim on one of the gate's queue's units for `priority`, whose wait the gate causes is
    /// charged to `charged`.
    pub(crate) fn claim(&self, priority: Priority, charged: Resource) -> GatedClaim<'_> {
        GatedClaim {
            gate: self,
            priority,
            charged,
        }
    }

    /// adds `by` to the count, which holds the gate's waiters back from the next grant on.
    pub(crate) fn raise(&self, by: u64) {
        let mut state = self.queue.lock();
        state.gate_mut(self.key).count += by;
    }

    /// takes `by` off the count, and grants the queue's free units to the waiters it opened for,
    /// in their priority's order. it runs from a parked output's `drop`, so it takes the lock as
    /// a drop does.
    pub(crate) fn lower(&self, by: u64) {
        let mut state = self.queue.lock_in_drop();
        if let Some(gate) = state.gate(self.key) {
            gate.count -= by;
        }
        Queue::grant(&self.queue, &mut state);
    }
}

impl Drop for Gate {
    /// frees the gate's slot. a gated ask borrows its gate until it's granted or dropped, so every
    /// waiter still in the slot's heap is one already given up, and goes with it.
    fn drop(&mut self) {
        let mut state = self.queue.lock_in_drop();
        let entry = &mut state.gates[self.key.slot];
        if entry.generation == self.key.generation {
            entry.gate = None;
            entry.generation += 1;
            state.vacant.push(self.key.slot);
        }
    }
}

/// a gate's place in its queue's state; the generation tells a gate from one before it in the
/// same slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GateKey {
    slot: usize,
    generation: u64,
}

#[derive(Debug)]
struct Slot {
    generation: u64,
    gate: Option<GateState>,
}

#[derive(Debug)]
struct GateState {
    count: u64,
    limit: u64,
    waiting: BinaryHeap<Waiter>,
    /// the passes that found the gate closed over waiters while units were free, oldest first:
    /// what a waiter's wait is charged to the gate from, read once at its grant. a pass is kept
    /// only when it reached a waiter: its reach falls below the gate's top. a reach below the
    /// gate's least urgent waiter is kept as reaching all of them, and one between two of the
    /// gate's waiters as it is. with no join since the last kept pass, one is kept only when it
    /// reached past it, so the log never grows with releases that reach none or no further. how
    /// short it stays rests on a claim about the engine, which the queue doesn't check: every
    /// unit-work claim a unit makes for its setup is gated, by its build's own gate, the claims a
    /// build makes ungated rank above its gated ones, and another build's waiters rank wholly
    /// above or below a build's.
    held: Vec<HeldBack>,
    /// whether a waiter joined since the last pass that held its waiters back.
    joined: bool,
    /// the least urgent waiter that joined since the heap was last empty: a pass that reached
    /// past it reached every waiter the gate has, however much further it went.
    least: Option<Rank>,
}

impl GateState {
    fn open(&self) -> bool {
        self.count < self.limit
    }
}

/// a pass that found a closed gate's waiters held back while units were free, at `at_ns`: units
/// were free for every waiter more urgent than `reached`, the last waiter the pass granted or
/// stopped at, and for every waiter at all when it's none, since units were left over.
#[derive(Debug, Clone, Copy)]
struct HeldBack {
    at_ns: u64,
    reached: Option<Rank>,
}

/// when `waiter` was first held back by its gate while a unit was free for it, from the gate's
/// log of `held`.
fn held_back(held: &[HeldBack], waiter: &Waiter) -> Option<u64> {
    held.get(waiter.held_from..)?
        .iter()
        .find(|pass| pass.reached.is_none_or(|reached| waiter.rank > reached))
        .map(|pass| pass.at_ns)
}

/// whether a pass that reached past `last` reached every waiter one that reached past `new` did.
fn covers(last: Option<Rank>, new: Option<Rank>) -> bool {
    match (last, new) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(last), Some(new)) => last <= new,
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
    ungated: BinaryHeap<Waiter>,
    gates: Vec<Slot>,
    vacant: Vec<usize>,
    /// how many waiters have asked, which orders waiters of equal priority by when they asked.
    asked: u64,
    visits: Visits,
}

impl State {
    /// the gate `key` names, while it's live.
    fn gate(&mut self, key: GateKey) -> Option<&mut GateState> {
        let entry = self.gates.get_mut(key.slot)?;
        entry
            .gate
            .as_mut()
            .filter(|_| entry.generation == key.generation)
    }

    fn gate_mut(&mut self, key: GateKey) -> &mut GateState {
        self.gate(key).expect("a live gate's slot holds it")
    }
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
    grant: oneshot::Sender<Granted>,
    /// the first of its gate's held-back passes that came after it joined.
    held_from: usize,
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

/// units granted to a waiter, and when its gate first held it back, if it did.
#[derive(Debug)]
struct Granted {
    permit: Permit,
    held_back: Option<u64>,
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
                ungated: BinaryHeap::new(),
                gates: Vec::new(),
                vacant: Vec::new(),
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

    /// `units` of the resource for `priority`, granted together, and only while the gate `gate`
    /// names, if any, is open: at once if they're free and no waiter they'd pass can be granted,
    /// otherwise once every more urgent waiter has had what it asked for. it says when the gate
    /// first held them back while they were free, if it did. dropping the future gives up its
    /// place.
    async fn acquire(
        self: &Arc<Self>,
        priority: Priority,
        units: NonZeroUsize,
        gate: Option<GateKey>,
    ) -> Granted {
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
            let mut waiter = Waiter {
                rank,
                units: units.get(),
                grant,
                held_from: 0,
            };
            match gate {
                None => state.ungated.push(waiter),
                Some(key) => {
                    let gate = state.gate_mut(key);
                    gate.joined = true;
                    gate.least = Some(gate.least.map_or(rank, |least| least.min(rank)));
                    waiter.held_from = gate.held.len();
                    gate.waiting.push(waiter);
                }
            }
            Self::grant(self, &mut state);
            granted
        };
        let granted = granted
            .await
            .expect("a queue lives as long as anything waits on it");
        asking.granted = true;
        granted
    }

    /// grants the free units to the waiters, most urgent first, looking only at the tops of the
    /// ungated heap and of the open gates' heaps; the first waiter that asks for more than are
    /// free stops the pass, so no waiter less urgent takes them meanwhile. a closed gate's
    /// waiters are left where they are, and the pass is kept in the gate's log only as that log
    /// says, so a release costs one look per gate, not per waiter.
    fn grant(queue: &Arc<Self>, state: &mut State) {
        if state.free == 0 {
            return;
        }
        let State {
            free,
            ungated,
            gates,
            visits,
            ..
        } = state;
        let mut last = None;
        let reached = loop {
            if *free == 0 {
                break last;
            }
            let mut best = top(ungated, visits).map(|rank| (rank, None));
            for (slot, entry) in gates.iter_mut().enumerate() {
                let Some(gate) = entry.gate.as_mut().filter(|gate| gate.open()) else {
                    continue;
                };
                if let Some(rank) = top(&mut gate.waiting, visits)
                    && best.is_none_or(|(most, _)| rank > most)
                {
                    best = Some((rank, Some(slot)));
                }
            }
            let Some((rank, source)) = best else {
                break None;
            };
            let heap = match source {
                None => &mut *ungated,
                Some(slot) => {
                    &mut gates[slot]
                        .gate
                        .as_mut()
                        .expect("the pass chose a live gate")
                        .waiting
                }
            };
            if heap.peek().expect("the pass chose a waiter").units > *free {
                break Some(rank);
            }
            let waiter = heap.pop().expect("the pass chose a waiter");
            visits.one();
            let held_back = match source {
                None => None,
                Some(slot) => {
                    let gate = gates[slot]
                        .gate
                        .as_mut()
                        .expect("the pass chose a live gate");
                    let held_back = held_back(&gate.held, &waiter);
                    if gate.waiting.is_empty() {
                        gate.held.clear();
                        gate.least = None;
                    }
                    held_back
                }
            };
            *free -= waiter.units;
            let granted = Granted {
                permit: Permit {
                    queue: Some(Arc::clone(queue)),
                    units: waiter.units,
                },
                held_back,
            };
            // the waiter gave up its place since it was checked; its permit mustn't give the
            // units back through a lock this pass holds.
            if let Err(mut lost) = waiter.grant.send(granted) {
                lost.permit.queue = None;
                *free += waiter.units;
            }
            last = Some(rank);
        };
        let mut now = None;
        for entry in gates.iter_mut() {
            let Some(gate) = entry.gate.as_mut() else {
                continue;
            };
            if gate.open() {
                continue;
            }
            // a reach at or above the gate's top waiter reached none of them. the top changes
            // while the gate is closed only by a join, which the next kept pass is checked against.
            let Some(top) = gate.waiting.peek().map(|waiter| waiter.rank) else {
                continue;
            };
            if reached.is_some_and(|reached| reached >= top) {
                continue;
            }
            let reached =
                reached.filter(|reached| gate.least.is_none_or(|least| *reached >= least));
            if !gate.joined
                && gate
                    .held
                    .last()
                    .is_some_and(|logged| covers(logged.reached, reached))
            {
                continue;
            }
            gate.held.push(HeldBack {
                at_ns: *now.get_or_insert_with(monotonic_ns),
                reached,
            });
            gate.joined = false;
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

    /// one unit of `queue` for `priority`, through no gate.
    async fn one(queue: &Arc<Queue>, priority: Priority) -> Permit {
        queue
            .acquire(priority, NonZeroUsize::MIN, None)
            .await
            .permit
    }

    /// one unit of `gate`'s queue for `priority`, through the gate.
    async fn gated(gate: &Gate, priority: Priority) -> Granted {
        gate.queue
            .acquire(priority, NonZeroUsize::MIN, Some(gate.key))
            .await
    }

    /// the waiters `queue`'s passes have popped since the last call.
    fn visits(queue: &Queue) -> usize {
        std::mem::take(&mut queue.lock().visits.0)
    }

    /// a closed gate on `queue`: its limit of one is reached.
    fn closed(queue: &Arc<Queue>) -> Gate {
        let gate = Gate::new(queue, 1);
        gate.raise(1);
        gate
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
        let mut pair = Box::pin(queue.acquire(priority(1, 5, 1), both, None));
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

    // waiters held back by a closed gate keep their places in priority order, so when the gate
    // opens the free unit goes to the most urgent of them, and each one given back to the next,
    // in the same order a gate-free queue would grant them, each charged to the gate from when
    // the unit was free for it.
    #[test]
    fn a_gate_that_opens_grants_its_waiters_in_priority_order() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = Queue::new(1);
            let gate = Arc::new(closed(&queue));
            let order = Arc::new(Mutex::new(Vec::new()));
            let mut waiting = tokio::task::JoinSet::new();
            for (name, priority) in [
                ("leaf", priority(1, 1, 1)),
                ("later build", priority(2, 9, 0)),
                ("chain", priority(1, 5, 2)),
            ] {
                let (gate, order) = (Arc::clone(&gate), Arc::clone(&order));
                waiting.spawn(async move {
                    let Granted { permit, held_back } = gated(&gate, priority).await;
                    order.lock().unwrap().push((name, held_back.is_some()));
                    drop(permit);
                });
                tokio::task::yield_now().await;
            }
            assert!(
                order.lock().unwrap().is_empty(),
                "a closed gate granted a unit"
            );
            assert_eq!(
                queue.lock().free,
                1,
                "a waiter held back took the free unit"
            );
            gate.lower(1);
            while waiting.join_next().await.is_some() {}
            assert_eq!(
                *order.lock().unwrap(),
                [("chain", true), ("leaf", true), ("later build", true)]
            );
        });
    }

    // a waiter on a closed gate keeps its place in priority order among the gate's waiters,
    // rather than going to the back when it's passed over. the count taken down with no pass, as
    // a lowering's subtraction alone would leave it, then a less urgent waiter on the same gate
    // asking: the grant its ask runs goes to the more urgent waiter already there.
    #[test]
    fn a_gated_waiter_keeps_its_place_while_its_gate_is_closed() {
        let queue = Queue::new(1);
        let gate = closed(&queue);
        let mut urgent = Box::pin(gated(&gate, priority(1, 5, 0)));
        assert!(
            poll_once(&mut urgent).is_none(),
            "a closed gate granted a unit"
        );
        queue.lock().gate_mut(gate.key).count -= 1;
        let mut later = Box::pin(gated(&gate, priority(1, 1, 1)));
        assert!(
            poll_once(&mut later).is_none(),
            "a less urgent waiter took the unit ahead of one already waiting on its gate"
        );
        assert!(
            poll_once(&mut urgent).is_some(),
            "the waiter already on the gate wasn't granted the free unit"
        );
    }

    // a closed gate holds back only its own waiters: with the most urgent waiter on a closed gate,
    // a less urgent ungated waiter and a less urgent one on an open gate are granted the free
    // units. it's what keeps one build's full room from stalling another build's work.
    #[test]
    fn a_closed_gate_at_the_head_holds_back_only_its_own_waiters() {
        let queue = Queue::new(2);
        let shut = closed(&queue);
        let open = Gate::new(&queue, 1);
        let mut first = Box::pin(gated(&shut, priority(1, 9, 0)));
        assert!(
            poll_once(&mut first).is_none(),
            "a closed gate granted a unit"
        );
        assert!(
            poll_once(&mut Box::pin(one(&queue, priority(2, 1, 0)))).is_some(),
            "an ungated waiter was held behind a closed gate's"
        );
        assert!(
            poll_once(&mut Box::pin(gated(&open, priority(2, 1, 1)))).is_some(),
            "an open gate's waiter was held behind a closed gate's"
        );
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
        let mut pair = Box::pin(queue.acquire(priority(1, 5, 1), both, None));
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
        assert_eq!(pair.permit.units, 2);
        assert!(poll_once(&mut single).is_none());
        drop(pair);
        assert!(
            poll_once(&mut single).is_some(),
            "a grant of two given back didn't grant the next waiter"
        );
    }

    // an earlier build's closed gate with many waiters at the head: each release grants a later
    // build's ungated waiter and pops that one waiter, never the closed gate's.
    #[test]
    fn a_release_past_a_closed_gate_looks_at_none_of_its_waiters() {
        let queue = Queue::new(2);
        let held: Vec<Permit> = (0..2)
            .map(|unit| poll_once(&mut Box::pin(one(&queue, priority(2, 1, unit)))).unwrap())
            .collect();
        let shut = closed(&queue);
        let mut early: Vec<_> = (0..64)
            .map(|unit| Box::pin(gated(&shut, priority(1, 1, unit))))
            .collect();
        for waiter in &mut early {
            assert!(poll_once(waiter).is_none());
        }
        let mut late: Vec<_> = (0..2)
            .map(|unit| Box::pin(one(&queue, priority(2, 1, 2 + unit))))
            .collect();
        for waiter in &mut late {
            assert!(poll_once(waiter).is_none());
        }
        visits(&queue);
        for permit in held {
            drop(permit);
            assert_eq!(
                visits(&queue),
                1,
                "a release looked at more than the waiter it granted"
            );
        }
        assert!(late.iter_mut().all(|waiter| poll_once(waiter).is_some()));
        assert_eq!(
            queue.lock().gate_mut(shut.key).held.len(),
            1,
            "the closed gate's log grew with the releases, though each reached all its waiters"
        );
    }

    // one build whose room is full: every waiter is on its closed gate, so a release grants
    // nothing and pops no waiter, however many wait.
    #[test]
    fn a_release_with_only_a_closed_gate_waiting_looks_at_none_of_them() {
        let queue = Queue::new(2);
        let held: Vec<Permit> = (0..2)
            .map(|unit| poll_once(&mut Box::pin(one(&queue, priority(1, 1, unit)))).unwrap())
            .collect();
        let shut = closed(&queue);
        let mut waiting: Vec<_> = (0..64)
            .map(|unit| Box::pin(gated(&shut, priority(1, 1, 2 + unit))))
            .collect();
        for waiter in &mut waiting {
            assert!(poll_once(waiter).is_none());
        }
        visits(&queue);
        for permit in held {
            drop(permit);
            assert_eq!(
                visits(&queue),
                0,
                "a release looked at a closed gate's waiters"
            );
        }
        assert!(waiting.iter_mut().all(|waiter| poll_once(waiter).is_none()));
    }

    // an earlier build granting down its own waiters past a later build's closed gate: no release
    // reaches the closed gate's waiters, so none is logged on it, however many releases there are.
    #[test]
    fn releases_that_reach_none_of_a_closed_gate_s_waiters_leave_its_log_alone() {
        let queue = Queue::new(4);
        let held: Vec<Permit> = (0..4)
            .map(|unit| poll_once(&mut Box::pin(one(&queue, priority(1, 1, unit)))).unwrap())
            .collect();
        let shut = closed(&queue);
        let mut late: Vec<_> = (0..64)
            .map(|unit| Box::pin(gated(&shut, priority(2, 1, unit))))
            .collect();
        for waiter in &mut late {
            assert!(poll_once(waiter).is_none());
        }
        let mut early: Vec<_> = (0..4)
            .map(|unit| Box::pin(one(&queue, priority(1, 1, 4 + unit))))
            .collect();
        for waiter in &mut early {
            assert!(poll_once(waiter).is_none());
        }
        drop(held);
        let granted: Vec<Permit> = early
            .iter_mut()
            .map(|waiter| poll_once(waiter).expect("a unit freed went past the closed gate"))
            .collect();
        assert!(
            queue.lock().gate_mut(shut.key).held.is_empty(),
            "releases that reached none of the closed gate's waiters were logged on it"
        );
        drop(granted);
    }

    // a panic while the queue's lock is held poisons it, and the drops that take the lock then run
    // as a panic unwinds, where a second panic aborts with no cause named. they recover the guard:
    // a permit, an ask given up before its grant, a parked output's lowering and a gate all run
    // after such a panic.
    #[test]
    fn a_panic_under_the_queue_s_lock_leaves_its_drops_working() {
        let queue = Queue::new(1);
        let held = poll_once(&mut Box::pin(one(&queue, priority(1, 1, 0)))).unwrap();
        let gate = closed(&queue);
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
        // a parked output's drop lowers its gate.
        gate.lower(1);
        drop(gate);
        assert_eq!(
            queue.lock_in_drop().free,
            1,
            "a unit given back after the panic was lost"
        );
    }

    // what a gate held a waiter back for starts when a unit was first free for it while the gate
    // was closed: not before it asked, and not while more urgent waiters had every free unit. two
    // units held, a waiter on a closed gate, and a more urgent ungated one: the first unit freed
    // goes to the ungated waiter, so the gate's wait starts only with the second.
    #[test]
    fn a_gated_wait_is_charged_from_when_a_unit_was_free_for_the_waiter() {
        let queue = Queue::new(2);
        let first = poll_once(&mut Box::pin(one(&queue, priority(1, 1, 0)))).unwrap();
        let second = poll_once(&mut Box::pin(one(&queue, priority(1, 1, 1)))).unwrap();
        let shut = closed(&queue);
        let mut waiter = Box::pin(gated(&shut, priority(2, 1, 0)));
        assert!(poll_once(&mut waiter).is_none());
        let mut urgent = Box::pin(one(&queue, priority(1, 9, 2)));
        assert!(poll_once(&mut urgent).is_none());
        drop(first);
        let _urgent = poll_once(&mut urgent).expect("the free unit skipped the urgent waiter");
        let before_free = monotonic_ns();
        drop(second);
        let after_free = monotonic_ns();
        shut.lower(1);
        let Granted { held_back, .. } = poll_once(&mut waiter).expect("the gate opened");
        let held_back = held_back.expect("the gate held the waiter back while a unit was free");
        assert!(
            (before_free..=after_free).contains(&held_back),
            "the gate's wait didn't start when a unit was first free for its waiter"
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
