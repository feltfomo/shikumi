//! what the runtime thread spends issuing units that are ready together: a build that releases
//! many units at once asks for each of them on its one runtime thread, so whatever an ask costs
//! there is paid once per unit before the last unit is asked for. it's a binary of its own because
//! it counts every allocation the runtime thread makes.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_derivation::{StoreName, StorePath};
use shikumi_engine::{Choice, Config, Engine, Plan, Unit};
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

/// each recorded allocation, as when it was made on the monotonic clock and its size, so the
/// stretch of the build the trace names can be read from them; preallocated, since the allocator
/// can't allocate to record itself.
const EVENTS: usize = 1 << 20;
static AT: [AtomicU64; EVENTS] = [const { AtomicU64::new(0) }; EVENTS];
static SIZE: [AtomicU64; EVENTS] = [const { AtomicU64::new(0) }; EVENTS];
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Counting;

fn counted(size: usize) {
    if COUNTED.get() {
        let event = NEXT.fetch_add(1, Ordering::Relaxed);
        if event < EVENTS {
            AT[event].store(monotonic_ns(), Ordering::Relaxed);
            SIZE[event].store(size as u64, Ordering::Relaxed);
        }
    }
}

// SAFETY: every call goes straight to the system allocator with the caller's own arguments; the
// records are a thread-local cell and atomics, which never allocate.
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

/// what the runtime thread allocated issuing a ready set, from run-setup's end to the last
/// admission ask.
#[derive(Debug)]
struct Issued {
    asks: usize,
    allocations: u64,
    bytes: u64,
    largest: u64,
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
            Config {
                dir: store.dir().clone(),
                work_dir: shikumi_engine::WorkPlace::on_disk(directory.path().join("work")),
                slots: NonZeroUsize::new(2).unwrap(),
                choice: Choice::Edit,
                cache: shikumi_engine::Cache {
                    dir: shikumi_state::CacheDir::new(directory.path().join("cache")),
                    handed: shikumi_engine::WorkPlace::on_disk(directory.path().join("handed")),
                },
                sessions: None::<PathBuf>,
                machine: None,
                cores: NonZeroUsize::new(4).unwrap(),
            },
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
            allocations: 0,
            bytes: 0,
            largest: 0,
        };
        for event in 0..recorded {
            if (set_up..=last).contains(&AT[event].load(Ordering::Relaxed)) {
                let size = SIZE[event].load(Ordering::Relaxed);
                issued.allocations += 1;
                issued.bytes += size;
                issued.largest = issued.largest.max(size);
            }
        }
        issued
    })
}

/// the most a ready unit may allocate on the runtime thread between run-setup's end and the last
/// ask. what's issued with every ready unit is moved into fresh memory there, one unit after
/// another, so it's what the step before its last ask waits behind: the unit's decision and its
/// ask, a few kilobytes, never the state of the steps past them, which is allocated as the unit
/// reaches them.
const PER_UNIT: u64 = 6 << 10;

// a ready set's units are issued on the runtime thread one after another before the last of them
// asks, so each costs only its decision and its ask there, the same however many are ready.
#[test]
fn issuing_a_ready_set_costs_each_unit_only_its_ask() {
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
    assert!(
        per_many <= PER_UNIT,
        "{per_many} bytes a unit issuing {MANY}: {said}"
    );
    assert!(
        per_many <= per_few + per_few / 4,
        "a unit cost {per_few} bytes among {FEW} and {per_many} among {MANY}: {said}"
    );
}
