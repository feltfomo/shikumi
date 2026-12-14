//! what asking for units that are ready together costs the run that asks: a build that releases
//! many units at once asks for each in turn, so whatever an ask costs is paid once per unit before
//! the last unit is asked for. the build here runs on a current-thread runtime, so every ask is
//! made on its one thread, and it's a binary of its own because it counts every allocation that
//! thread makes.

mod common;
#[path = "common/config.rs"]
mod config;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_derivation::{StoreName, StorePath};
use shikumi_engine::{Choice, Engine, Plan, Unit};
use shikumi_state::Database;
use shikumi_testing::runtime;
use shikumi_trace::{Chain, Release, Resource, Step, Trace, monotonic_ns};
use shikumi_transport::MemoryStore;

use common::Store;

thread_local! {
    /// whether this thread's allocations are recorded: a const-initialised cell with no
    /// destructor, so reading it never allocates.
    static COUNTED: Cell<bool> = const { Cell::new(false) };
}

/// each recorded allocation, as when it was made on the monotonic clock, its size and the task it
/// was made in, so the stretch of the build the trace names can be read from them; preallocated,
/// since the allocator can't allocate to record itself.
const EVENTS: usize = 1 << 20;
static AT: [AtomicU64; EVENTS] = [const { AtomicU64::new(0) }; EVENTS];
static SIZE: [AtomicU64; EVENTS] = [const { AtomicU64::new(0) }; EVENTS];
static TASK: [AtomicU64; EVENTS] = [const { AtomicU64::new(OUTSIDE) }; EVENTS];
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// an allocation made outside every task, such as by the build's own future.
const OUTSIDE: u64 = 0;

struct Counting;

fn counted(size: usize) {
    if COUNTED.get() {
        let event = NEXT.fetch_add(1, Ordering::Relaxed);
        if event < EVENTS {
            AT[event].store(monotonic_ns(), Ordering::Relaxed);
            SIZE[event].store(size as u64, Ordering::Relaxed);
            TASK[event].store(task(), Ordering::Relaxed);
        }
    }
}

/// the task being polled, as its id's hash with the low bit set so it's never [`OUTSIDE`]. Tokio
/// 1.54.1 keeps the id in a const-initialised thread local (src/runtime/context.rs), which a
/// counted thread has set up long before, and SipHash keeps its state on the stack, so neither
/// allocates.
fn task() -> u64 {
    tokio::task::try_id().map_or(OUTSIDE, |id| {
        let mut hasher = DefaultHasher::new();
        id.hash(&mut hasher);
        hasher.finish() | 1
    })
}

// SAFETY: every call goes straight to the system allocator with the caller's own arguments; the
// records are a thread-local cell, atomics and the task's id, none of which allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        counted(layout.size());
        // SAFETY: the caller's layout is passed on unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the pointer came from `alloc` above with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        counted(new_size);
        // SAFETY: the pointer came from this allocator with this layout.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// `units` units that read nothing, so all of them are ready at once, each writing its own
/// number, so no two share an action.
struct Together {
    units: Vec<Unit>,
    store: Store,
}

impl Together {
    fn new(store: &Store, units: usize) -> Self {
        Self {
            units: (0..units)
                .map(|unit| Unit {
                    name: format!("unit-{unit}"),
                    inputs: Vec::new(),
                })
                .collect(),
            store: store.clone(),
        }
    }
}

impl Plan for Together {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, _: &[StorePath]) -> Result<Action, String> {
        let script = format!("echo {unit} > $out");
        Ok(Action::new(
            StoreName::new(self.units[unit].name.clone()).map_err(|e| e.to_string())?,
            Family::new("test").map_err(|e| e.to_string())?,
            Work::Compile,
            Writes::Directory,
            "x86_64-linux",
            Program {
                package: self.store.busybox.clone(),
                path: "bin/busybox".to_owned(),
            },
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(self.store.in_directory(&script))))
    }
}

/// what the run allocated asking for a ready set, from run-setup's end to the last admission ask,
/// outside the units' tasks.
#[derive(Debug)]
struct Issued {
    asks: usize,
    /// the asks made in a unit's task, not by the run, whose cost the count would leave out.
    in_unit_tasks: usize,
    allocations: u64,
    bytes: u64,
    largest: u64,
    /// each allocation over 64 KiB, in the order made: what a failure is broken down by.
    large: Vec<u64>,
}

/// a build of `units` units ready together, and what its runtime thread allocated issuing them.
fn issued(units: usize) -> Issued {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let plan = Arc::new(Together::new(&store, units));
    runtime().block_on(async {
        let (engine, fallback) = Engine::<MemoryStore>::new(
            store.shared(),
            database,
            config::config(
                store.dir().clone(),
                directory.path(),
                NonZeroUsize::new(2).unwrap(),
                Choice::Edit,
            ),
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        let trace = Arc::new(Trace::start());
        NEXT.store(0, Ordering::Relaxed);
        COUNTED.set(true);
        engine.build(plan, &trace, Chain::start()).await.unwrap();
        COUNTED.set(false);
        let recorded = NEXT.load(Ordering::Relaxed);
        assert!(
            recorded <= EVENTS,
            "{recorded} allocations outran the record"
        );
        let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
        let start = finished.header.started_at_monotonic_ns;
        let set_up = finished
            .spans
            .iter()
            .find(|span| span.step() == Step::RunSetup)
            .map(|span| start + span.end_ns())
            .expect("a build that runs units sets them up");
        let asks: Vec<u64> = finished
            .spans
            .iter()
            .flat_map(|span| span.released())
            .filter_map(|release| match release {
                Release::Queued {
                    resource: Resource::Admission,
                    asked_ns,
                    ..
                } => Some(start + asked_ns),
                _ => None,
            })
            .collect();
        let last = *asks.iter().max().expect("every unit asks for admission");
        let mut issued = Issued {
            asks: asks.len(),
            in_unit_tasks: 0,
            allocations: 0,
            bytes: 0,
            largest: 0,
            large: Vec::new(),
        };
        // the run asks for each unit itself, outside every unit's task, so what it allocates for
        // them is what's made outside the units' tasks up to the last ask. a unit admitted at once
        // has its task made and polled before the last ask, and that task's allocations are left
        // out. a run of allocations is one task's up to the next made elsewhere.
        let mut polling = None;
        // each run of one task's allocations: when it began, and whether it was a unit's task.
        let mut runs: Vec<(u64, bool)> = Vec::new();
        for event in 0..recorded {
            let task = TASK[event].load(Ordering::Relaxed);
            if polling != Some(task) {
                polling = Some(task);
                runs.push((AT[event].load(Ordering::Relaxed), task != OUTSIDE));
            }
            if task == OUTSIDE && (set_up..=last).contains(&AT[event].load(Ordering::Relaxed)) {
                let size = SIZE[event].load(Ordering::Relaxed);
                issued.allocations += 1;
                issued.bytes += size;
                issued.largest = issued.largest.max(size);
                if size > 64 << 10 {
                    issued.large.push(size);
                }
            }
        }
        // what's counted rests on each ask being made by the run, outside the units' tasks: an
        // ask made in a unit's task would leave its cost out. an ask falls in the last run of
        // allocations begun by then.
        issued.in_unit_tasks = asks
            .iter()
            .filter(|&&ask| {
                let begun = runs.partition_point(|&(began, _)| began <= ask);
                begun.checked_sub(1).is_some_and(|run| runs[run].1)
            })
            .count();
        issued
    })
}

/// the most the run may allocate for a ready unit between run-setup's end and the last ask. the
/// run asks for every ready unit one after another, so it's what the step before the last ask
/// waits behind: the unit's ask and what the run keeps of it until its grant, a few kilobytes,
/// never the state of the steps past it, which is allocated as the unit reaches them.
const PER_UNIT: u64 = 6 << 10;

// a ready set's units are asked for by the run one after another, outside their tasks, so each
// costs the run only its ask there, the same however many are ready.
#[test]
fn asking_for_a_ready_set_costs_the_run_each_unit_only_its_ask() {
    const FEW: usize = 32;
    const MANY: usize = 256;
    let few = issued(FEW);
    let many = issued(MANY);
    let (per_few, per_many) = (few.bytes / FEW as u64, many.bytes / MANY as u64);
    let said = format!("{FEW} units: {few:?}; {MANY} units: {many:?}");
    assert!(
        few.asks >= FEW && many.asks >= MANY,
        "a unit never asked for admission: {said}"
    );
    assert_eq!(
        (few.in_unit_tasks, many.in_unit_tasks),
        (0, 0),
        "an ask came from a unit's task, not the run, so the count leaves its cost out: {said}"
    );
    assert!(
        per_many <= PER_UNIT,
        "{per_many} bytes a unit issuing {MANY}: {said}"
    );
    assert!(
        per_many <= per_few + per_few / 4,
        "a unit cost {per_few} bytes among {FEW} and {per_many} among {MANY}: {said}"
    );
}
