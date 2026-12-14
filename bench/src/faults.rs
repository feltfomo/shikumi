//! `bar faults`: what each timed build of a bar's job, Shikumi's and Cargo's in the same rounds,
//! met of the machine's memory: its process tree's major faults by the file each read and where
//! that file lived, in memory or on disk, the time its threads spent switched out before each
//! fault ended, and its counts of faults and switches beside its wall; the same over its first
//! 50 ms, and over each late step a Shikumi build's trace names, on its own thread. it reads two
//! system-wide captures on the monotonic clock, of major faults with their addresses and of
//! context switches, as docs/bench/readings.md records them; the job's `cores record`, whose
//! samples give each process's parent; its kept traces; and the machine's mount table, which says
//! what filesystem each mapped file's device is.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;

use crate::cores::{Edge, Record as Cores};
use crate::perf_data::{Mapping, Read, Sample};
use crate::record::{Mechanism, Record};

/// how long after its thread came back on a CPU a fault may end and still be the fault that
/// stretch was spent in. a thread woken inside a fault goes on in the kernel to map the page and
/// account the fault, which emits the event at the end of `handle_mm_fault` (mm/memory.c at
/// v7.3, `mm_account_fault`), with no user code between, so the gap is the fault path's own
/// work. the bound is a choice, not a measurement of that gap, and it isn't tuned to any run's
/// figures. a larger one would take a stretch spent asleep in a syscall, after which the thread
/// ran briefly and then took a fault that never blocked, as a swap-in from compressed memory
/// doesn't. a smaller one would drop a fault whose path after waking is long, such as one that
/// retried. either error moves faults between placed and unplaced, which the reading prints.
pub const NEAR_NS: u64 = 1_000_000;

/// how far before a build's window its switch capture is read, so a stretch that began before
/// the build's timer is still found.
const BEFORE_NS: u64 = 1_000_000_000;

/// how much of a build's start its own figures are given for.
pub const START_NS: u64 = 50_000_000;

/// where a mapped file lived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Place {
    /// on a tmpfs, such as the memory root: a fault there is a swap-in.
    Memory,
    /// on any other filesystem: a fault there reads the file.
    Disk,
    /// a device the mount table doesn't list, such as a mount only a build's sandbox had.
    Unknown,
    /// the mapping's record named no device: an MMAP record, or an MMAP2 record carrying the
    /// file's build ID in the device's place, as perf records them unless told
    /// `--no-buildid-mmap`. a fault with no mapping at all is here too.
    NotRecorded,
}

impl Place {
    fn name(self) -> &'static str {
        match self {
            Place::Memory => "memory",
            Place::Disk => "disk",
            Place::Unknown => "unknown device",
            Place::NotRecorded => "no device recorded",
        }
    }
}

/// each mounted device's place, from the mount table's text, as /proc/self/mountinfo has it:
/// a tmpfs is memory, every other filesystem disk.
#[derive(Debug, Clone, Default)]
pub struct Places(BTreeMap<(u32, u32), Place>);

impl Places {
    pub fn of(mountinfo: &str) -> Self {
        let mut out = BTreeMap::new();
        for line in mountinfo.lines() {
            let mut fields = line.split(' ');
            let Some(dev) = fields.nth(2) else { continue };
            let Some((major, minor)) = dev.split_once(':') else {
                continue;
            };
            let (Ok(major), Ok(minor)) = (major.parse(), minor.parse()) else {
                continue;
            };
            // the filesystem's type follows the separator, after the optional fields.
            let Some(kind) = fields.skip_while(|field| *field != "-").nth(1) else {
                continue;
            };
            let place = match kind {
                "tmpfs" => Place::Memory,
                _ => Place::Disk,
            };
            out.entry((major, minor)).or_insert(place);
        }
        Self(out)
    }

    fn of_dev(&self, dev: Option<(u32, u32)>) -> Place {
        match dev {
            None => Place::NotRecorded,
            Some(dev) => self.0.get(&dev).copied().unwrap_or(Place::Unknown),
        }
    }
}

/// one timed build as the reading gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timed {
    pub row: String,
    pub round: u32,
    /// the build, as [`crate::placement::of_record`] names it.
    pub candidate: String,
    pub cargo: bool,
    pub wall_ns: u64,
    /// what the build met over its timer, its first [`START_NS`], and each of its late steps on
    /// its own thread, or why it couldn't be read.
    pub met: Result<Builds, String>,
}

/// what one build met, over its timer and its parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Builds {
    pub whole: Met,
    pub start: Met,
    /// each late step, by its step's name, over its stretch from ready to start.
    pub late: Vec<(String, Met)>,
}

/// faults and switches inside a window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Met {
    pub faults: usize,
    pub switches: usize,
    /// the stretches placed before faults, summed.
    pub blocked_ns: u64,
    /// faults with no stretch of their thread's just before they ended: they didn't block, or
    /// their stretch wasn't recorded.
    pub unplaced: usize,
    /// by where the faulting file lived: its faults and the stretches placed before them.
    pub places: BTreeMap<Place, (usize, u64)>,
    /// by file: where it lived, its faults and the stretches placed before them, the most blocked
    /// first.
    pub files: Vec<(String, Place, usize, u64)>,
}

/// what the captures hold, indexed once for every build's reading.
#[derive(Debug)]
pub struct Index<'r> {
    faults: &'r [Sample],
    switches: &'r [Sample],
    by_tid: BTreeMap<i64, Vec<u64>>,
    by_cpu: BTreeMap<u32, Vec<u64>>,
    regions: BTreeMap<i64, Vec<&'r Mapping>>,
    parents: &'r BTreeMap<i64, i64>,
    places: &'r Places,
}

impl<'r> Index<'r> {
    pub fn new(
        faults: &'r Read,
        switches: &'r Read,
        parents: &'r BTreeMap<i64, i64>,
        places: &'r Places,
    ) -> Self {
        // each map is one pass over a list of millions, so the three passes run side by side; the
        // lists are in time order, so each key's times come out sorted.
        let ((by_tid, by_cpu), regions) = shikumi_parallel::rayon::join(
            || {
                shikumi_parallel::rayon::join(
                    || grouped(&switches.samples, |sample| (sample.tid, sample.at_ns)),
                    || grouped(&switches.samples, |sample| (sample.cpu, sample.at_ns)),
                )
            },
            || grouped(&faults.mappings, |mapping| (mapping.pid, mapping)),
        );
        Self {
            faults: &faults.samples,
            switches: &switches.samples,
            by_tid,
            by_cpu,
            regions,
            parents,
            places,
        }
    }

    /// what `pids` met from `from_ns` to `to_ns`, only `tid`'s faults and switches where one is
    /// given.
    pub fn met(&self, pids: &BTreeSet<i64>, (from_ns, to_ns): (u64, u64), tid: Option<i64>) -> Met {
        let inside = |sample: &Sample| {
            pids.contains(&sample.pid)
                && tid.is_none_or(|tid| sample.tid == tid)
                && (from_ns..=to_ns).contains(&sample.at_ns)
        };
        let mut met = Met {
            switches: in_time(self.switches, from_ns, to_ns)
                .iter()
                .filter(|sample| inside(sample))
                .count(),
            ..Met::default()
        };
        let mut files: BTreeMap<(String, Place), (usize, u64)> = BTreeMap::new();
        for fault in in_time(self.faults, from_ns, to_ns)
            .iter()
            .filter(|fault| inside(fault))
        {
            met.faults += 1;
            let stretch = self.stretch(fault);
            let region = fault
                .addr
                .and_then(|addr| self.region(fault.pid, fault.at_ns, addr));
            let (file, place) = match region {
                Some(region) => (
                    region.file.clone(),
                    self.places.of_dev(region.id.map(|id| id.dev)),
                ),
                None => ("no mapping holds it".to_owned(), Place::NotRecorded),
            };
            let ns = stretch.unwrap_or(0);
            let entry = files.entry((file, place)).or_default();
            entry.0 += 1;
            entry.1 += ns;
            let by_place = met.places.entry(place).or_default();
            by_place.0 += 1;
            by_place.1 += ns;
            met.blocked_ns += ns;
            if stretch.is_none() {
                met.unplaced += 1;
            }
        }
        met.files = files
            .into_iter()
            .map(|((file, place), (faults, ns))| (file, place, faults, ns))
            .collect();
        met.files
            .sort_by(|a, b| b.3.cmp(&a.3).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
        met
    }

    /// the stretch `fault`'s thread spent switched out just before the fault ended: from its own
    /// last switch-out to the last switch-out on the fault's CPU, which is when it came back on
    /// there, if that's within [`NEAR_NS`] of the fault's end. a context-switch sample doesn't say
    /// whether the thread was preempted, so a preemption inside the fault's handling is counted in
    /// its stretch.
    fn stretch(&self, fault: &Sample) -> Option<u64> {
        let before = |times: &Vec<u64>| {
            let k = times.partition_point(|at| *at < fault.at_ns);
            (k > 0).then(|| times[k - 1])
        };
        let out = before(self.by_tid.get(&fault.tid)?)?;
        let back = before(self.by_cpu.get(&fault.cpu)?)?;
        (out < back && fault.at_ns - back <= NEAR_NS).then(|| back - out)
    }

    /// the region of `pid`'s that held `addr` at `at_ns`, the latest mapped first; a pid with no
    /// such region has its parent's, which a child keeps across fork until it execs.
    fn region(&self, pid: i64, at_ns: u64, addr: u64) -> Option<&'r Mapping> {
        let mut at = pid;
        for _ in 0..64 {
            if let Some(found) = self.regions.get(&at).and_then(|mapped| {
                mapped.iter().rev().find(|region| {
                    region.at_ns <= at_ns
                        && region.start <= addr
                        && addr - region.start < region.len
                })
            }) {
                return Some(found);
            }
            at = *self.parents.get(&at)?;
        }
        None
    }
}

/// `items`' values by their keys, each key's in `items`' order.
fn grouped<'i, T, K: Ord, V>(
    items: &'i [T],
    key_value: impl Fn(&'i T) -> (K, V),
) -> BTreeMap<K, Vec<V>> {
    let mut out: BTreeMap<K, Vec<V>> = BTreeMap::new();
    for item in items {
        let (key, value) = key_value(item);
        out.entry(key).or_default().push(value);
    }
    out
}

/// the samples of `samples`, sorted by time, from `from_ns` to `to_ns`.
fn in_time(samples: &[Sample], from_ns: u64, to_ns: u64) -> &[Sample] {
    let from = samples.partition_point(|sample| sample.at_ns < from_ns);
    let to = samples.partition_point(|sample| sample.at_ns <= to_ns);
    &samples[from..to.max(from)]
}

/// a timed build's process tree as the job's `cores record` saw it: its root, the bench's first
/// child listed inside its timed step, when that sample first listed it, and every process whose
/// parents lead to it.
#[derive(Debug, Clone)]
pub struct Timer {
    pub root: i64,
    /// the first sample that listed the root, within a sample's interval after it started.
    pub seen_ns: u64,
    pub pids: BTreeSet<i64>,
}

/// every timed build of a record, and every listed process's parent, which they share.
#[derive(Debug, Clone)]
pub struct Timers {
    pub parents: BTreeMap<i64, i64>,
    /// in `records`' order, or why a build wasn't found.
    pub each: Vec<Result<Timer, String>>,
}

/// each of `records`' timed builds as `cores` saw it.
pub fn timers(records: &[Record], cores: &Cores) -> Timers {
    let bench = i64::from(cores.header.child_pid);
    let mut parents: BTreeMap<i64, i64> = BTreeMap::new();
    let mut first: BTreeMap<i64, u64> = BTreeMap::new();
    for sample in &cores.samples {
        for process in &sample.processes {
            let pid = i64::from(process.pid);
            parents.entry(pid).or_insert(i64::from(process.ppid));
            first.entry(pid).or_insert(sample.at_ns);
        }
    }
    let mut children: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for (pid, parent) in &parents {
        children.entry(*parent).or_default().push(*pid);
    }
    let marks = timed_marks(&cores.steps);
    let each = records
        .iter()
        .map(|record| {
            let key = (
                record.scenario().name().to_owned(),
                record.iteration(),
                crate::placement::of_record(record),
            );
            let (from, to) = marks
                .get(&key)
                .copied()
                .ok_or("no timed-build step marks it in the cores record")?;
            let (root, seen_ns) = children
                .get(&bench)
                .into_iter()
                .flatten()
                .filter_map(|pid| Some((*pid, *first.get(pid)?)))
                .filter(|(_, seen)| (from..=to).contains(seen))
                .min_by_key(|(_, seen)| *seen)
                .ok_or("no process the bench started inside its timed step")?;
            Ok(Timer {
                root,
                seen_ns,
                pids: descendants(root, &children),
            })
        })
        .collect();
    Timers { parents, each }
}

/// where a build's inputs are: its records, the job's cores record and traces, the two captures,
/// and the machine's mount table.
#[derive(Debug)]
pub struct Inputs<'i> {
    pub records: &'i [Record],
    pub cores: &'i Cores,
    pub traces: &'i Path,
    pub faults: &'i Path,
    pub switches: &'i Path,
    pub places: &'i Places,
}

/// every timed build of the inputs' records, the builds read side by side.
pub fn read(inputs: &Inputs<'_>) -> Result<Vec<Timed>, String> {
    let timers = timers(inputs.records, inputs.cores);
    let windows: Vec<(u64, u64)> = timers
        .each
        .iter()
        .zip(inputs.records)
        .filter_map(|(timer, record)| {
            let seen = timer.as_ref().ok()?.seen_ns;
            Some((
                seen.saturating_sub(BEFORE_NS),
                seen + record.wall_time_ns() + BEFORE_NS,
            ))
        })
        .collect();
    let (faults, switches) = shikumi_parallel::rayon::join(
        || crate::perf_data::read(inputs.faults, &windows),
        || crate::perf_data::read(inputs.switches, &windows),
    );
    let ((faults, _), (switches, _)) = (faults?, switches?);
    let index = Index::new(&faults, &switches, &timers.parents, inputs.places);
    inputs
        .records
        .par_iter()
        .zip(timers.each.par_iter())
        .map(|(record, timer)| {
            let timer = match timer {
                Ok(timer) => timer,
                Err(why) => return Ok(timed(record, Err(why.clone()))),
            };
            // the root's exec, from its COMM record, is its timer's start; the cores sample that
            // first listed it is within a sample's interval after.
            let from_ns = faults
                .comms
                .iter()
                .filter(|comm| {
                    comm.pid == timer.root && comm.tid == comm.pid && comm.at_ns <= timer.seen_ns
                })
                .map(|comm| comm.at_ns)
                .max()
                .unwrap_or(timer.seen_ns);
            let late = late_steps(record, inputs.traces)?;
            let builds = builds(&index, timer, (from_ns, record.wall_time_ns()), &late);
            Ok(timed(record, Ok(builds)))
        })
        .collect()
}

/// a late step of a build's trace: its name, when it could start and when it did on the monotonic
/// clock, and the worker it waited on.
#[derive(Debug, Clone)]
struct LateWindow {
    name: String,
    ready_ns: u64,
    started_ns: u64,
    /// the worker's thread id; none in a trace from before workers, whose one runtime thread was
    /// its root's main thread.
    worker: Option<u32>,
}

/// what `timer`'s build met over its wall from `from_ns`, its first [`START_NS`], and each of
/// `late`'s windows.
fn builds(
    index: &Index<'_>,
    timer: &Timer,
    (from_ns, wall_ns): (u64, u64),
    late: &[LateWindow],
) -> Builds {
    Builds {
        whole: index.met(&timer.pids, (from_ns, from_ns + wall_ns), None),
        start: index.met(&timer.pids, (from_ns, from_ns + START_NS), None),
        late: late
            .iter()
            .map(|late| {
                let thread = late.worker.map_or(timer.root, i64::from);
                let met = index.met(&timer.pids, (late.ready_ns, late.started_ns), Some(thread));
                (late.name.clone(), met)
            })
            .collect(),
    }
}

fn timed(record: &Record, met: Result<Builds, String>) -> Timed {
    Timed {
        row: record.scenario().name().to_owned(),
        round: record.iteration(),
        candidate: crate::placement::of_record(record),
        cargo: record.candidate().mechanism == Mechanism::Cargo,
        wall_ns: record.wall_time_ns(),
        met,
    }
}

/// each step of `record`'s kept trace that started late, as the late reader counts them, by its
/// step's name and unit; none for a record whose trace wasn't kept, such as Cargo's.
fn late_steps(record: &Record, traces: &Path) -> Result<Vec<LateWindow>, String> {
    let Some(kept) = crate::traces::kept(record, traces)? else {
        return Ok(Vec::new());
    };
    let start_ns = kept.started_ns;
    let spans = crate::steps::spans(&kept.lines);
    Ok(
        shikumi_trace::past_bound(&spans, &crate::steps::wakes(&kept.lines))
            .into_iter()
            .filter(|late| late.is_late())
            .map(|late| LateWindow {
                name: match &late.unit {
                    Some(unit) => format!("{} of {unit}", late.step),
                    None => late.step.to_string(),
                },
                ready_ns: start_ns + late.allowed_ns,
                started_ns: start_ns + late.at_ns,
                worker: late.worker,
            })
            .collect(),
    )
}

/// each timed-build step's start and end, by row, round and candidate, as
/// [`crate::placement::of_record`] names it: the bar marks one step per timed build, which
/// [`crate::bar::timed_build`] reads, so two Shikumi builds of one round are two steps.
fn timed_marks(steps: &[crate::cores::StepLine]) -> BTreeMap<(String, u32, String), (u64, u64)> {
    let mut out: BTreeMap<(String, u32, String), (u64, u64)> = BTreeMap::new();
    for step in steps {
        let Some(key) = crate::bar::timed_build(step.mark.name.as_str()) else {
            continue;
        };
        let entry = out.entry(key).or_insert((0, u64::MAX));
        match step.mark.edge {
            Edge::Start => entry.0 = step.at_ns,
            Edge::End => entry.1 = step.at_ns,
        }
    }
    out
}

/// `root` and every process whose parents lead to it.
fn descendants(root: i64, children: &BTreeMap<i64, Vec<i64>>) -> BTreeSet<i64> {
    let mut out = BTreeSet::from([root]);
    let mut next = vec![root];
    while let Some(pid) = next.pop() {
        for child in children.get(&pid).into_iter().flatten() {
            if out.insert(*child) {
                next.push(*child);
            }
        }
    }
    out
}

/// the reading as text: each timed build, Shikumi's beside Cargo's in each row and round, then the
/// reading's limits.
pub fn render(builds: &[Timed]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let ms = |ns: u64| ns as f64 / 1e6;
    const WRITING: &str = "writing to a String can't fail";
    // one stretch's line, then its `shown` most faulted files.
    let section = |out: &mut String, label: &str, met: &Met, shown: usize| {
        let places: Vec<String> = met
            .places
            .iter()
            .map(|(place, (faults, ns))| {
                format!("{} {faults} faults {:.3} ms", place.name(), ms(*ns))
            })
            .collect();
        writeln!(
            out,
            "  {label}: {} major faults, {} switches; {:.3} ms switched out before its faults, {} \
             faults with no stretch placed; by where the file lived: {}",
            met.faults,
            met.switches,
            ms(met.blocked_ns),
            met.unplaced,
            if places.is_empty() {
                "none".to_owned()
            } else {
                places.join(", ")
            }
        )
        .expect(WRITING);
        for (file, place, faults, ns) in met.files.iter().take(shown) {
            writeln!(
                out,
                "    {:10.3} ms  {faults:6} faults  {}  {file}",
                ms(*ns),
                place.name()
            )
            .expect(WRITING);
        }
    };
    for build in builds {
        let side = match build.cargo {
            true => "Cargo".to_owned(),
            false => format!("Shikumi {}", build.candidate),
        };
        writeln!(
            out,
            "round {} {} {side}: wall {:.2} s",
            build.round,
            build.row,
            build.wall_ns as f64 / 1e9
        )
        .expect(WRITING);
        match &build.met {
            Err(why) => writeln!(out, "  not read: {why}").expect(WRITING),
            Ok(builds) => {
                section(&mut out, "its timer", &builds.whole, 8);
                let first = format!("its first {} ms", START_NS / 1_000_000);
                section(&mut out, &first, &builds.start, 4);
                for (step, met) in &builds.late {
                    let late = format!("late step {step}, on its own thread");
                    section(&mut out, &late, met, 4);
                }
            }
        }
    }
    write!(
        out,
        "\nthe limits of this reading: a fault's stretch is its thread's switch-out to its return \
         on the fault's CPU, when it returned within {:.1} ms of the fault's end; a fault that \
         blocked twice keeps only its last stretch, so it reads short; a fault with no such stretch \
         is counted apart, not as 0; and a context switch's sample doesn't say whether the thread \
         was preempted, so a preemption inside a fault's handling is counted in its stretch. a \
         file's place is its mapping's device in the mount table: memory for a tmpfs, disk for \
         any other; a device the table lacks is an unknown device, and a mapping whose record \
         carried a build ID in the device's place has no device recorded.\n",
        ms(NEAR_NS)
    )
    .expect(WRITING);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    fn sample(pid: i64, tid: i64, cpu: u32, at_ns: u64, addr: Option<u64>) -> Sample {
        Sample {
            pid,
            tid,
            cpu,
            at_ns,
            kernel: Vec::new(),
            user: Vec::new(),
            addr,
        }
    }

    /// the mount table's lines for the devices the tests' regions name: R6's btrfs at 0:37 and
    /// the machine's /dev/shm, a tmpfs, at 0:44, as /proc/self/mountinfo printed them.
    const MOUNTS: &str = "47 1 0:37 /@ / rw,noatime shared:1 - btrfs /dev/mapper/cryptroot rw\n\
                          48 45 0:44 / /dev/shm rw,nosuid,nodev shared:16 - tmpfs tmpfs rw\n";

    fn region(pid: i64, at_ns: u64, start: u64, dev: (u32, u32), file: &str) -> Mapping {
        Mapping {
            pid,
            at_ns,
            start,
            len: 0x1000,
            pgoff: 0,
            file: file.to_owned(),
            id: Some(crate::perf_data::FileId { dev, ino: 0 }),
        }
    }

    fn captures() -> (Read, Read) {
        let faults = Read {
            samples: vec![
                sample(7, 7, 0, 30 * MS, Some(0x1800)),
                sample(7, 7, 0, 150 * MS + 10, Some(0x1800)),
                sample(8, 8, 1, 400 * MS, Some(0x5800)),
                sample(9, 9, 0, 500 * MS, Some(0x1800)),
                sample(7, 7, 0, 2000 * MS, Some(0x1800)),
            ],
            mappings: vec![
                region(7, 5, 0x1000, (0, 37), "/nix/store/x-shikumi/bin/shikumi"),
                region(7, 6, 0x5000, (0, 44), "/dev/shm/root/session/dep-graph.bin"),
            ],
            ..Read::default()
        };
        let switches = Read {
            samples: vec![
                sample(7, 7, 0, 100 * MS, None),
                sample(0, 0, 0, 150 * MS, None),
                sample(8, 8, 1, 200 * MS, None),
                sample(9, 9, 1, 300 * MS, None),
            ],
            ..Read::default()
        };
        (faults, switches)
    }

    // a device the table lists has its filesystem's place, one it lacks is unknown, and a
    // mapping that named no device, as one carrying a build ID, says so rather than guessing.
    #[test]
    fn a_device_the_table_lacks_and_a_mapping_without_one_are_told_apart() {
        let places = Places::of(MOUNTS);
        assert_eq!(places.of_dev(Some((0, 44))), Place::Memory);
        assert_eq!(places.of_dev(Some((0, 37))), Place::Disk);
        assert_eq!(places.of_dev(Some((0, 99))), Place::Unknown);
        assert_eq!(places.of_dev(None), Place::NotRecorded);
    }

    // a fault of the build's thread placed after its thread came back on the fault's CPU just
    // before it ended gets that stretch and its file; one whose thread had run since gets none and
    // is counted apart; a child's fault in a region its parent mapped is named by the parent's;
    // each file's place is its device's filesystem, a tmpfs memory and btrfs disk; a fault and a
    // switch outside the tree or the window aren't counted.
    #[test]
    fn a_build_s_faults_get_their_files_places_and_the_stretch_before_each() {
        let (faults, switches) = captures();
        let parents = BTreeMap::from([(8, 7)]);
        let places = Places::of(MOUNTS);
        let index = Index::new(&faults, &switches, &parents, &places);
        let met = index.met(&BTreeSet::from([7, 8]), (100 * MS, 1000 * MS), None);
        assert_eq!(
            met,
            Met {
                faults: 2,
                switches: 2,
                blocked_ns: 50 * MS,
                unplaced: 1,
                places: BTreeMap::from([(Place::Memory, (1, 0)), (Place::Disk, (1, 50 * MS))]),
                files: vec![
                    (
                        "/nix/store/x-shikumi/bin/shikumi".to_owned(),
                        Place::Disk,
                        1,
                        50 * MS
                    ),
                    (
                        "/dev/shm/root/session/dep-graph.bin".to_owned(),
                        Place::Memory,
                        1,
                        0
                    ),
                ],
            }
        );
    }

    /// a late step, compile of c0193, from 100 to 450 ms, waiting on `worker`.
    fn late_window(worker: Option<u32>) -> LateWindow {
        LateWindow {
            name: "compile of c0193".to_owned(),
            ready_ns: 100 * MS,
            started_ns: 450 * MS,
            worker,
        }
    }

    // a build whose root is 7, over a second from 0: its timer holds its three faults; its first
    // 50 ms only the fault at 30 ms; and a late step from 100 to 450 ms of a trace from before
    // workers only the root's own thread's fault there and its switch, not its child's fault at
    // 400 ms.
    #[test]
    fn a_build_s_start_and_a_late_step_count_only_their_own_window_and_thread() {
        let (faults, switches) = captures();
        let parents = BTreeMap::from([(8, 7)]);
        let places = Places::of(MOUNTS);
        let index = Index::new(&faults, &switches, &parents, &places);
        let timer = Timer {
            root: 7,
            seen_ns: 0,
            pids: BTreeSet::from([7, 8]),
        };
        let late = [late_window(None)];
        let builds = builds(&index, &timer, (0, 1000 * MS), &late);
        assert_eq!(builds.whole.faults, 3);
        assert_eq!((builds.start.faults, builds.start.files.len()), (1, 1));
        assert_eq!(builds.start.files[0].0, "/nix/store/x-shikumi/bin/shikumi");
        let (step, met) = &builds.late[0];
        assert_eq!(step, "compile of c0193");
        assert_eq!((met.faults, met.switches, met.blocked_ns), (1, 1, 50 * MS));
    }

    // a late step waits on the worker that started it, a thread of the root's other than its main
    // one, where the build's future never runs: its window counts that worker's two faults, not
    // the main thread's one.
    #[test]
    fn a_late_step_counts_its_worker_s_faults() {
        let faults = Read {
            samples: vec![
                sample(7, 7, 0, 200 * MS, Some(0x1800)),
                sample(7, 70, 1, 250 * MS, Some(0x1800)),
                sample(7, 70, 1, 300 * MS, Some(0x1800)),
            ],
            mappings: vec![region(
                7,
                5,
                0x1000,
                (0, 37),
                "/nix/store/x-shikumi/bin/shikumi",
            )],
            ..Read::default()
        };
        let switches = Read::default();
        let parents = BTreeMap::new();
        let places = Places::of(MOUNTS);
        let index = Index::new(&faults, &switches, &parents, &places);
        let timer = Timer {
            root: 7,
            seen_ns: 0,
            pids: BTreeSet::from([7]),
        };
        let late = [late_window(Some(70))];
        let builds = builds(&index, &timer, (0, 1000 * MS), &late);
        assert_eq!(
            builds.late[0].1.faults, 2,
            "a late step's window read a thread other than its worker"
        );
    }

    // two Shikumi builds timed in one round, the layout Shikumi makes and a placed one, are two
    // steps by their candidates' names, each with its own window, beside Cargo's: none of them
    // takes another's marks.
    #[test]
    fn two_shikumi_builds_of_one_round_keep_their_own_timed_steps() {
        let mark = |at_ns: u64, edge: Edge, candidate: &str| crate::cores::StepLine {
            at_ns,
            mark: crate::cores::StepMark {
                edge,
                name: shikumi_contract::Text::new(format!(
                    "round 0 build cold {candidate}: timed build"
                ))
                .unwrap(),
                cgroup: None,
                writeback: None,
            },
        };
        let plain = "a1+b2";
        let placed = "a1+b2-placed-sessions";
        let marks = timed_marks(&[
            mark(10, Edge::Start, "cargo"),
            mark(20, Edge::End, "cargo"),
            mark(30, Edge::Start, plain),
            mark(40, Edge::End, plain),
            mark(50, Edge::Start, placed),
            mark(60, Edge::End, placed),
        ]);
        let window = |candidate: &str| marks[&("cold".to_owned(), 0, candidate.to_owned())];
        assert_eq!(
            (window("cargo"), window(plain), window(placed)),
            ((10, 20), (30, 40), (50, 60))
        );
    }
}
