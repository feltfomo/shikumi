//! the machine's reserve while a build's runs write in memory: which of its runs are in memory,
//! whether a run placed on a reading of the machine's available memory keeps the reserve, the
//! readings at each run's end and on a timer while any run is in memory, and the stop of runs in
//! memory once a reading nears the reserve. a memory filesystem's pages can only be swapped, and
//! nothing bounds what a run writes once it's placed, so only a reading of what the machine has
//! left can hold the reserve, as docs/architecture/memory-root.md says.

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

/// what each of a build's runs in memory is counted as still able to write there when another is
/// placed: it decides how many runs a build places in memory before its readings have to hold the
/// reserve. it doesn't bound what the runs write between two readings, which on a large crate's cold
/// build has come to many runs' charge at once, as docs/bench/readings.md records under "The
/// reserve's charge". [`MARGIN`] and the readings every [`EVERY`] hold such a burst, stopping the
/// newest run whatever it was charged. it isn't a run's room, [`crate::owned::RUN_ROOM`], which
/// bounds what one run may hold on a filesystem's free space.
pub const RUN_CHARGE: u64 = 32 << 20;

/// the available memory that leaves a build of `slots` just room enough to place a run in memory
/// for each slot above the line a reading drains at: a machine held there drains as soon as the
/// build's runs grow past their first wave. a measurement that holds the machine near the reserve
/// on purpose reads it here, so it can't drift from the engine's own line.
pub fn near_reserve(slots: usize) -> u64 {
    let slots = u64::try_from(slots).unwrap_or(u64::MAX);
    RESERVE
        .saturating_add(MARGIN)
        .saturating_add(RUN_CHARGE.saturating_mul(slots))
}

/// why a build stopped placing runs in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drained {
    /// a reading neared the reserve.
    Reserve,
    /// a reading found the machine unreadable, and nothing then holds the reserve.
    Unread,
}

/// a build's runs in memory and the reserve they keep.
#[derive(Debug)]
pub(crate) struct Reserve {
    machine: Machine,
    /// what a run placed in memory is counted as still able to write.
    room: u64,
    /// whether a reading has neared the reserve: no run starts in memory again in this build.
    drained: AtomicBool,
    /// whether a reading found the machine unreadable, which drains the build as well.
    unread: AtomicBool,
    runs: Mutex<Runs>,
    /// told when a run enters memory or leaves it.
    changed: Notify,
}

#[derive(Debug, Default)]
struct Runs {
    next: u64,
    /// the runs in memory whose processes are running, oldest first, each with its stop.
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

/// a run that writes in memory, from its placement until it's dropped as its run ends: its stop,
/// and through [`Self::writing`] its count against the reserve.
#[derive(Debug)]
pub(crate) struct InMemory<'a> {
    reserve: &'a Reserve,
    stop: Arc<Stop>,
}

impl<'a> InMemory<'a> {
    pub(crate) fn stop(&self) -> &Stop {
        &self.stop
    }

    /// counts the run against the reserve, at its whole room, until what's returned is dropped.
    /// only a run's process writes, so its count runs from the build slot the process takes to
    /// its exit: a run admitted and waiting for a slot writes nothing, and counting it would
    /// drain a build whose machine has room.
    pub(crate) fn writing(&self) -> Writing<'a> {
        let at = {
            let mut runs = self
                .reserve
                .runs
                .lock()
                .expect("no panic holds the runs in memory");
            let at = runs.next;
            runs.next += 1;
            runs.live.push((at, self.stop.clone()));
            at
        };
        self.reserve.changed.notify_one();
        Writing {
            reserve: self.reserve,
            at,
        }
    }
}

/// a run's count against the reserve while its process may write.
#[derive(Debug)]
pub(crate) struct Writing<'a> {
    reserve: &'a Reserve,
    at: u64,
}

impl Drop for Writing<'_> {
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
    /// a build's reserve on `machine`, each of its runs in memory charged [`RUN_CHARGE`].
    pub(crate) fn of_build(machine: Machine) -> Self {
        Self::new(machine, RUN_CHARGE)
    }

    /// the reserve of a build whose runs in memory are each counted as able to write `room` more.
    pub(crate) fn new(machine: Machine, room: u64) -> Self {
        Self {
            machine,
            room,
            drained: AtomicBool::new(false),
            unread: AtomicBool::new(false),
            runs: Mutex::default(),
            changed: Notify::new(),
        }
    }

    /// whether a reading has neared the reserve during the build, or failed.
    pub(crate) fn drained(&self) -> bool {
        self.drained.load(Ordering::Acquire)
    }

    /// whether a reading during the build found the machine unreadable.
    pub(crate) fn unread(&self) -> bool {
        self.unread.load(Ordering::Acquire)
    }

    /// why the build stopped placing runs in memory, if it did.
    pub(crate) fn why_drained(&self) -> Option<Drained> {
        if self.unread() {
            Some(Drained::Unread)
        } else {
            self.drained().then_some(Drained::Reserve)
        }
    }

    /// the machine a placement reads for [`Self::admits`], none once the build has drained, since
    /// a drained build places no run in memory whatever a reading says.
    pub(crate) fn to_read(&self) -> Option<Machine> {
        (!self.drained()).then(|| self.machine.clone())
    }

    /// whether a run placed now keeps the reserve, with [`MARGIN`] above it, while it and every
    /// run in memory write their whole room, by `available`, the reading its placement took of
    /// [`Self::to_read`]'s machine on the blocking pool. one that doesn't drains the build, and so
    /// does a machine that can't be read, since nothing then holds the reserve.
    pub(crate) fn admits(&self, available: Option<u64>) -> bool {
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
        match available {
            Some(available) if available >= needed => true,
            Some(_) => {
                self.drain();
                false
            }
            None => {
                self.lose_reading();
                false
            }
        }
    }

    /// a run placed to write in memory, not counted until its process starts.
    pub(crate) fn enter(&self) -> InMemory<'_> {
        InMemory {
            reserve: self,
            stop: Arc::new(Stop::default()),
        }
    }

    fn drain(&self) {
        self.drained.store(true, Ordering::Release);
    }

    /// drains the build for a reading that failed, and records that it did.
    fn lose_reading(&self) {
        self.unread.store(true, Ordering::Release);
        self.drain();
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
    /// memory, and on each reading under [`RESERVE`] and [`MARGIN`], or that fails, drains the
    /// build and stops its newest run in memory. it never returns: the build drops it once its
    /// units are done. each reading is a file read on the blocking pool, never on the runtime's
    /// thread.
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
            match available {
                Some(available) if available >= RESERVE + MARGIN => {}
                Some(_) => {
                    self.drain();
                    self.stop_newest();
                }
                None => {
                    self.lose_reading();
                    self.stop_newest();
                }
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

    /// whether `reserve` admits a run on a reading taken as a placement takes it.
    fn admitted(reserve: &Reserve) -> bool {
        reserve.admits(reserve.to_read().and_then(|machine| machine.available()))
    }

    // nothing bounds what a run in memory writes once it's placed, so a run placed now is counted
    // with every run already in memory, each at its whole room: the run that would take the
    // machine under the reserve and its margin goes to disk, and the build goes to disk from it.
    #[test]
    fn a_run_placed_counts_the_room_every_run_in_memory_may_still_take() {
        let room = 64 * MIB;
        let (reserve, _directory) = planted(room, RESERVE + MARGIN + 3 * room);
        let (first, second) = (reserve.enter(), reserve.enter());
        let (_first, _second) = (first.writing(), second.writing());
        assert!(
            admitted(&reserve),
            "a third run fits with two in memory, each at its room"
        );
        let third = reserve.enter();
        let _third = third.writing();
        assert!(
            !admitted(&reserve),
            "a fourth run was placed in memory though the three there could take the machine \
             under its reserve"
        );
        assert!(
            reserve.drained(),
            "the short reading didn't drain the build"
        );
        drop((first, second, third, _first, _second, _third));
        assert!(
            !admitted(&reserve),
            "a drained build placed a run in memory again"
        );
    }

    // a build's runs in memory are each charged what a run grows the memory filesystem by, not a
    // run's whole room: with every one of 16 slots' runs writing there, a machine with 4 GiB
    // available still keeps the reserve and its margin, since none of the runs measured grew the
    // filesystem by more than a few MiB, and charging each one 256 MiB drained such a build with
    // gigabytes left.
    #[test]
    fn a_build_charges_each_run_in_memory_its_measured_growth() {
        let directory = tempfile::tempdir().unwrap();
        let meminfo = directory.path().join("meminfo");
        plant(&meminfo, 4 << 30);
        let reserve = Reserve::of_build(Machine::at(&meminfo));
        let placed: Vec<_> = (0..16).map(|_| reserve.enter()).collect();
        let _writing: Vec<_> = placed.iter().map(InMemory::writing).collect();
        assert!(
            admitted(&reserve),
            "a run was sent to disk with 16 runs in memory and 4 GiB available"
        );
        assert!(!reserve.drained(), "the build drained with 4 GiB available");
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
            let _writing = (older.writing(), newer.writing());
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

    // a machine that can't be read can't keep its reserve: a build reading none placed its runs
    // in memory, writing there unbounded. it places none, and says the machine was unread.
    #[test]
    fn a_machine_that_cant_be_read_places_no_run_in_memory() {
        let directory = tempfile::tempdir().unwrap();
        let reserve = Reserve::new(Machine::at(&directory.path().join("missing")), MIB);
        assert!(
            !admitted(&reserve),
            "a run was placed in memory on a machine that couldn't be read"
        );
        assert!(
            reserve.drained() && reserve.unread(),
            "the unread machine didn't drain the build, saying why"
        );
    }

    // a reading that fails mid-build stops the newest run in memory, as a reading under the line
    // does, and the build says the machine went unread.
    #[test]
    fn a_reading_that_fails_stops_the_newest_run_in_memory() {
        let (reserve, directory) = planted(MIB, 16 << 30);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let newer = reserve.enter();
            let _writing = newer.writing();
            std::fs::remove_file(directory.path().join("meminfo")).unwrap();
            let stopped = async {
                tokio::time::timeout(Duration::from_secs(5), newer.stop().stopped())
                    .await
                    .expect("a failed reading stopped no run");
            };
            tokio::select! {
                () = stopped => {}
                () = reserve.watch() => unreachable!("the watch never returns"),
            }
            assert!(
                reserve.drained() && reserve.unread(),
                "the failed reading didn't drain the build, saying why"
            );
        });
    }
}
