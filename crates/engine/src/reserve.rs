//! the machine's reserve while a build's runs write in memory: which of its runs are in memory,
//! the readings of the machine's available memory at each run's placement and end and on a timer
//! while any run is in memory, and the stop of runs in memory once a reading nears the reserve. a
//! memory filesystem's pages can only be swapped, and nothing bounds what a run writes once it's
//! placed, so only a reading of what the machine has left can hold the reserve, as
//! docs/architecture/memory-root.md says.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shikumi_state::memory::{Machine, RESERVE};
use tokio::sync::Notify;

/// how often the build reads the machine's memory while a run of its is in memory. between two
/// readings the runs in memory write unread, which is what [`MARGIN`] covers.
const EVERY: Duration = Duration::from_millis(100);

/// how far above [`RESERVE`] a reading stops a run in memory, so the stop lands before the reserve
/// is reached: what the runs in memory write between two readings, and what a stopped run's
/// directory holds until its removal gives it back. docs/bench/readings.md, under "The reserve's
/// margin", records the readings it's held against.
pub const MARGIN: u64 = 1 << 30;

/// the available memory that leaves a build of `slots` just room enough to place a run in memory
/// for each slot above the line a reading drains at: a machine held there drains as soon as the
/// build's runs grow past their first wave. a measurement that holds the machine near the reserve
/// on purpose reads it here, so it can't drift from the engine's own line.
pub fn near_reserve(slots: usize) -> u64 {
    let slots = u64::try_from(slots).unwrap_or(u64::MAX);
    RESERVE
        .saturating_add(MARGIN)
        .saturating_add(crate::owned::RUN_ROOM.saturating_mul(slots))
}

/// a build's runs in memory and the reserve they keep.
#[derive(Debug)]
pub(crate) struct Reserve {
    machine: Machine,
    /// what a run placed in memory is counted as still able to write.
    room: u64,
    /// whether a reading has neared the reserve: no run starts in memory again in this build.
    drained: AtomicBool,
    runs: Mutex<Runs>,
    /// told when a run enters memory or leaves it.
    changed: Notify,
}

#[derive(Debug, Default)]
struct Runs {
    next: u64,
    /// the runs in memory, oldest first, each with its stop.
    live: Vec<(u64, Arc<Stop>)>,
}

/// a run's stop: set once a reading nears the reserve and this run is the newest still in memory.
#[derive(Debug, Default)]
pub(crate) struct Stop {
    stopped: AtomicBool,
    told: Notify,
}

impl Stop {
    /// waits until the run is stopped.
    pub(crate) async fn stopped(&self) {
        loop {
            let told = self.told.notified();
            tokio::pin!(told);
            told.as_mut().enable();
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            told.await;
        }
    }
}

/// a run in memory, from its placement until it's dropped as its run ends.
#[derive(Debug)]
pub(crate) struct InMemory<'a> {
    reserve: &'a Reserve,
    at: u64,
    stop: Arc<Stop>,
}

impl InMemory<'_> {
    pub(crate) fn stop(&self) -> &Stop {
        &self.stop
    }
}

impl Drop for InMemory<'_> {
    fn drop(&mut self) {
        self.reserve
            .runs
            .lock()
            .expect("no panic holds the runs in memory")
            .live
            .retain(|(at, _)| *at != self.at);
        self.reserve.changed.notify_one();
    }
}

impl Reserve {
    /// the reserve of a build whose runs in memory are each counted as able to write `room` more.
    pub(crate) fn new(machine: Machine, room: u64) -> Self {
        Self {
            machine,
            room,
            drained: AtomicBool::new(false),
            runs: Mutex::default(),
            changed: Notify::new(),
        }
    }

    /// whether a reading has neared the reserve during the build.
    pub(crate) fn drained(&self) -> bool {
        self.drained.load(Ordering::Acquire)
    }

    /// whether a run placed now keeps the reserve, with [`MARGIN`] above it, while it and every
    /// run in memory write their whole room. one that doesn't drains the build. a machine that
    /// can't be read admits it, as a build with no reading would.
    pub(crate) fn admits(&self) -> bool {
        if self.drained() {
            return false;
        }
        let counted = self
            .runs
            .lock()
            .expect("no panic holds the runs in memory")
            .live
            .len() as u64;
        let needed = (counted + 1)
            .saturating_mul(self.room)
            .saturating_add(RESERVE + MARGIN);
        match self.machine.available() {
            Some(available) if available < needed => {
                self.drain();
                false
            }
            _ => true,
        }
    }

    /// counts a run in memory until what's returned is dropped.
    pub(crate) fn enter(&self) -> InMemory<'_> {
        let stop = Arc::new(Stop::default());
        let at = {
            let mut runs = self.runs.lock().expect("no panic holds the runs in memory");
            let at = runs.next;
            runs.next += 1;
            runs.live.push((at, stop.clone()));
            at
        };
        self.changed.notify_one();
        InMemory {
            reserve: self,
            at,
            stop,
        }
    }

    fn drain(&self) {
        self.drained.store(true, Ordering::Release);
    }

    /// stops the newest run in memory not yet stopped, if there is one.
    fn stop_newest(&self) {
        let runs = self.runs.lock().expect("no panic holds the runs in memory");
        if let Some((_, stop)) = runs
            .live
            .iter()
            .rev()
            .find(|(_, stop)| !stop.stopped.load(Ordering::Acquire))
        {
            stop.stopped.store(true, Ordering::Release);
            stop.told.notify_one();
        }
    }

    fn any_in_memory(&self) -> bool {
        !self
            .runs
            .lock()
            .expect("no panic holds the runs in memory")
            .live
            .is_empty()
    }

    /// reads the machine at each run's entry and end, and every [`EVERY`] while any run is in
    /// memory, and on each reading under [`RESERVE`] and [`MARGIN`] drains the build and stops
    /// its newest run in memory. it never returns: the build drops it once its units are done.
    /// each reading is a file read on the blocking pool, never on the runtime's thread.
    pub(crate) async fn watch(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.any_in_memory() {
                tokio::select! {
                    () = shikumi_parallel::sleep(EVERY) => {}
                    () = &mut changed => {}
                }
            } else {
                changed.await;
            }
            let machine = self.machine.clone();
            let available = shikumi_parallel::blocking(move || machine.available()).await;
            if available.is_some_and(|available| available < RESERVE + MARGIN) {
                self.drain();
                self.stop_newest();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    /// a reserve whose runs each count `room`, reading a meminfo of the test's own that says
    /// `available` bytes, which it returns to be written again.
    fn planted(room: u64, available: u64) -> (Reserve, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let meminfo = directory.path().join("meminfo");
        plant(&meminfo, available);
        (Reserve::new(Machine::at(&meminfo), room), directory)
    }

    fn plant(meminfo: &std::path::Path, available: u64) {
        std::fs::write(
            meminfo,
            format!(
                "MemTotal:       {} kB\nMemAvailable:   {} kB\n",
                (64 << 30) >> 10,
                available >> 10
            ),
        )
        .unwrap();
    }

    // nothing bounds what a run in memory writes once it's placed, so a run placed now is counted
    // with every run already in memory, each at its whole room: the run that would take the
    // machine under the reserve and its margin goes to disk, and the build goes to disk from it.
    #[test]
    fn a_run_placed_counts_the_room_every_run_in_memory_may_still_take() {
        let room = 64 * MIB;
        let (reserve, _directory) = planted(room, RESERVE + MARGIN + 3 * room);
        let (first, second) = (reserve.enter(), reserve.enter());
        assert!(
            reserve.admits(),
            "a third run fits with two in memory, each at its room"
        );
        let third = reserve.enter();
        assert!(
            !reserve.admits(),
            "a fourth run was placed in memory though the three there could take the machine \
             under its reserve"
        );
        assert!(
            reserve.drained(),
            "the short reading didn't drain the build"
        );
        drop((first, second, third));
        assert!(
            !reserve.admits(),
            "a drained build placed a run in memory again"
        );
    }

    // a reading under the reserve and its margin, while the machine is still over the reserve,
    // stops the newest run in memory and leaves the older one, a run a reading.
    #[test]
    fn a_reading_near_the_reserve_stops_the_newest_run_in_memory() {
        let (reserve, directory) = planted(MIB, 16 << 30);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (older, newer) = (reserve.enter(), reserve.enter());
            plant(&directory.path().join("meminfo"), RESERVE + MARGIN / 2);
            let stopped = async {
                tokio::time::timeout(Duration::from_secs(5), newer.stop().stopped())
                    .await
                    .expect("a reading near the reserve stopped no run");
            };
            tokio::select! {
                () = stopped => {}
                () = reserve.watch() => unreachable!("the watch never returns"),
            }
            assert!(
                !older.stop().stopped.load(Ordering::Acquire),
                "the reading stopped the older run as well as the newest"
            );
            assert!(
                reserve.drained(),
                "the short reading didn't drain the build"
            );
        });
    }
}
