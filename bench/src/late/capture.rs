//! a job's perf capture as a breakdown reads it: every file at once on the pool, each kind kept
//! as far as a breakdown uses it, with every file that couldn't be read and why.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use shikumi_parallel::rayon::prelude::*;

use super::script::{Switch, script};
use super::system::{System, system_switches};
use super::thread::allocating;
use super::wakes::Wakes;

/// a perf capture a job kept, as far as a breakdown reads it: its system-wide switch records
/// within the late steps' windows, and the runtime threads' own stacks, cpu-clock samples and
/// processes.
#[derive(Debug, Clone)]
pub struct Capture {
    /// every switch of a `shikumi` process's main thread inside the windows, the only threads read
    /// as a runtime thread, with the CPU's sample before it, which is all a thread's stretches
    /// need of the rest; or why the system-wide capture couldn't be read.
    pub switches: Result<Vec<Switch>, String>,
    /// the windows the system-wide capture was read within, on its clock, merged where they meet:
    /// two read windows that overlap are one stretch of read time.
    pub decoded: Vec<(u64, u64)>,
    /// each runtime thread's stack capture's samples, by the thread.
    pub stacks: Captured<BTreeMap<i64, Vec<Switch>>>,
    /// each runtime thread's cpu-clock capture's samples, by the thread.
    pub ran: Captured<BTreeMap<i64, Vec<Switch>>>,
    /// the per-process captures, as much of them as a breakdown reads.
    pub threads: Captured<Processes>,
    /// each stack capture's user-stack copy in bytes, as its event asks for it, or why its header
    /// couldn't say.
    pub stack_dumps: Vec<(PathBuf, StackDump)>,
    /// the wakeup capture's wakeups within the windows the system-wide capture was read in, none
    /// when no wakeup capture was given, or why it couldn't be read.
    pub wakes: Option<Result<Wakes, String>>,
    pub timing: Timing,
    pub(super) system: Option<System>,
}

/// one kind of per-thread capture as a breakdown read it: what it kept of the files perf could
/// decode, and each file it couldn't, with why.
#[derive(Debug, Clone, Default)]
pub struct Captured<T> {
    pub kept: T,
    pub unread: Vec<(PathBuf, String)>,
}

impl<T: Default> Captured<T> {
    /// `reads` in their order, each file's read folded into what's kept by `keep`, or set aside
    /// as unread.
    fn of<R>(reads: Vec<(PathBuf, Result<R, String>)>, mut keep: impl FnMut(&mut T, R)) -> Self {
        let mut captured = Self {
            kept: T::default(),
            unread: Vec::new(),
        };
        for (file, read) in reads {
            match read {
                Ok(read) => keep(&mut captured.kept, read),
                Err(why) => captured.unread.push((file, why)),
            }
        }
        captured
    }
}

/// how long a capture's reads took.
#[derive(Debug, Clone, Copy, Default)]
pub struct Timing {
    /// the system-wide capture's first read, within the late steps' windows.
    pub system: Duration,
    /// the per-thread captures' reads together, which run beside the system-wide one, so the
    /// first read's wall is the longer of the two.
    pub per_thread: Duration,
    /// how many times the system-wide capture was read again past the first read's windows.
    pub widenings: usize,
    /// how long those reads took together.
    pub widened: Duration,
}

/// a sample of a thread inside the allocator, from a per-process capture: what a futex wait's
/// contenders are named by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allocating {
    pub tid: i64,
    pub at_ns: u64,
    /// the allocator's function it was in and the frame of Shikumi's own under it.
    pub what: String,
}

/// per-process captures as they're kept. a heavy build's capture follows every process it starts,
/// each compiler's included, and a breakdown reads only threads other than a process's main one
/// that were inside the allocator, so only those samples are held and the rest only counted.
#[derive(Debug, Clone, Default)]
pub struct Processes {
    /// each process's samples of its other threads inside the allocator, by the process.
    pub allocating: BTreeMap<i64, Vec<Allocating>>,
    /// every process a capture sampled.
    pub seen: BTreeSet<i64>,
}

impl Processes {
    /// a process's main thread is the one whose waits are broken down, so its own samples never
    /// name a contender.
    pub fn keep(&mut self, sample: Switch) {
        self.seen.insert(sample.pid);
        if sample.tid == sample.pid {
            return;
        }
        if let Some(what) = allocating(&sample.user) {
            self.allocating
                .entry(sample.pid)
                .or_default()
                .push(Allocating {
                    tid: sample.tid,
                    at_ns: sample.at_ns,
                    what,
                });
        }
    }

    /// how many samples are held.
    pub fn held(&self) -> usize {
        self.allocating.values().map(Vec::len).sum()
    }

    fn merge(&mut self, other: Processes) {
        self.seen.extend(other.seen);
        for (pid, mut samples) in other.allocating {
            self.allocating.entry(pid).or_default().append(&mut samples);
        }
    }
}

/// the files of a capture, and the `perf` program that unwinds the per-thread ones' stacks.
#[derive(Debug, Clone)]
pub struct CaptureFiles {
    pub perf: PathBuf,
    pub switches: Option<PathBuf>,
    pub stacks: Vec<PathBuf>,
    /// per-thread cpu-clock captures with frame-pointer chains, which name what a runtime thread
    /// ran.
    pub cpu: Vec<PathBuf>,
    /// per-process cpu-clock captures of every thread of a heavy build's process, which name who
    /// else was in the allocator while the runtime thread waited on its lock.
    pub threads: Vec<PathBuf>,
    /// a system-wide capture of scheduler wakeups with kernel chains, on for some builds, which
    /// names what woke a runtime thread waiting off its CPU.
    pub wakes: Option<PathBuf>,
}

/// reads `files` within `windows`, every file at once on the pool. the system-wide capture is read
/// by [`crate::perf_data`] only within the windows, its kernel frames named from this boot's
/// symbols; each per-thread capture by `perf script`, which unwinds its stacks.
pub fn read_capture(files: &CaptureFiles, windows: &[(u64, u64)]) -> Capture {
    read_capture_named(files, windows, Path::new("/proc/kallsyms"))
}

/// [`read_capture`], its kernel frames named from `kallsyms`.
pub(super) fn read_capture_named(
    files: &CaptureFiles,
    windows: &[(u64, u64)],
    kallsyms: &Path,
) -> Capture {
    let ((switches, system_wall), (read, per_thread_wall)) = shikumi_parallel::rayon::join(
        || {
            timed(|| {
                files
                    .switches
                    .as_deref()
                    .map(|file| system_switches(file, windows, kallsyms))
            })
        },
        || timed(|| per_thread(files)),
    );
    let (switches, system) = match switches {
        None => (Ok(Vec::new()), None),
        Some(Ok((system, switches))) => (Ok(switches), Some(system)),
        Some(Err(why)) => (Err(why), None),
    };
    let by_thread = |kept: &mut BTreeMap<i64, Vec<Switch>>, samples: Vec<Switch>| {
        for sample in samples {
            kept.entry(sample.tid).or_default().push(sample);
        }
    };
    let (stacks, stack_dumps): (Vec<_>, Vec<_>) = read
        .stacks
        .into_iter()
        .map(|((file, read), dump)| ((file.clone(), read), (file, dump)))
        .unzip();
    Capture {
        switches,
        decoded: crate::perf_data::merged(windows),
        stacks: Captured::of(stacks, by_thread),
        ran: Captured::of(read.ran, by_thread),
        threads: Captured::of(read.threads, Processes::merge),
        stack_dumps,
        wakes: None,
        timing: Timing {
            system: system_wall,
            per_thread: per_thread_wall,
            ..Timing::default()
        },
        system,
    }
}

/// a file's read and the file it was of.
type FileRead<T> = (PathBuf, Result<T, String>);

/// how many bytes of the user stack a stack capture copies a sample, none when it copies none, or
/// why its header couldn't say.
pub type StackDump = Result<Option<u32>, String>;

/// the per-thread captures' reads, each kind in its files' order.
struct PerThread {
    /// each stack capture's samples, with its user-stack copy in bytes.
    stacks: Vec<(FileRead<Vec<Switch>>, StackDump)>,
    ran: Vec<FileRead<Vec<Switch>>>,
    threads: Vec<FileRead<Processes>>,
}

/// every per-thread capture of `files` decoded side by side on the pool, the per-process ones as
/// [`Processes`] keeps them.
fn per_thread(files: &CaptureFiles) -> PerThread {
    let samples = |file: &PathBuf| {
        let mut samples = Vec::new();
        let read = script(&files.perf, file, |switch| samples.push(switch));
        (file.clone(), read.map(|()| samples))
    };
    let ((stacks, ran), threads) = shikumi_parallel::rayon::join(
        || {
            shikumi_parallel::rayon::join(
                || {
                    files
                        .stacks
                        .par_iter()
                        .map(|file| (samples(file), crate::perf_data::stack_dump_bytes(file)))
                        .collect()
                },
                || files.cpu.par_iter().map(samples).collect(),
            )
        },
        || {
            files
                .threads
                .par_iter()
                .map(|file| {
                    let mut kept = Processes::default();
                    let read = script(&files.perf, file, |sample| kept.keep(sample));
                    (file.clone(), read.map(|()| kept))
                })
                .collect()
        },
    );
    PerThread {
        stacks,
        ran,
        threads,
    }
}

fn timed<T>(work: impl FnOnce() -> T) -> (T, Duration) {
    let started = Instant::now();
    (work(), started.elapsed())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::late::fixtures::MS;
    use crate::late::script::scan;

    // a per-process capture of a build that started thousands of processes holds only its other
    // threads' samples inside the allocator: every process is counted, and nothing else of the
    // capture is kept, so what's read stays bounded by what a breakdown uses.
    #[test]
    fn a_per_process_capture_keeps_only_other_threads_in_the_allocator() {
        let mut text = String::new();
        for pid in 1000..6000 {
            text.push_str(&format!(
                "rustc {pid}/{pid} 1.000000010:\n\t55d0c0ffee00 malloc\n\n\
                 rustc {pid}/{} 1.000000020:\n\t55d0c0ffee10 memcpy\n\n",
                pid + 1
            ));
        }
        text.push_str(
            "shikumi 7/8 1.000000030:\n\t55d0c0ffee20 _int_free_chunk\n\t55d0c0ffee30 \
             <shikumi_engine::owned::Staging>::lease\n\n",
        );
        let mut kept = Processes::default();
        scan(text.as_bytes(), |sample| kept.keep(sample)).unwrap();
        assert_eq!(kept.seen.len(), 5001, "every process sampled is counted");
        assert_eq!(
            kept.held(),
            1,
            "only another thread's sample inside the allocator is held, not each process's samples"
        );
        assert_eq!(
            kept.allocating[&7],
            [Allocating {
                tid: 8,
                at_ns: 1_000_000_030,
                what: "in _int_free_chunk, from <shikumi_engine::owned::Staging>::lease".to_owned(),
            }]
        );
    }

    // a per-thread capture on a clock other than the monotonic one is refused before perf decodes
    // it, so none of its samples is matched against the system-wide capture's switches.
    #[test]
    fn a_per_thread_capture_on_another_clock_is_refused() {
        use crate::perf_data::tests::{AS_KEPT, Recorded, file_as, switch as raw};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rt-7.data");
        std::fs::write(
            &path,
            file_as(
                &[raw(7, 0, 10, &[])],
                Recorded {
                    clock: None,
                    ..AS_KEPT
                },
            ),
        )
        .unwrap();
        let files = CaptureFiles {
            perf: PathBuf::from("/nonexistent/perf"),
            switches: None,
            stacks: vec![path.clone()],
            cpu: vec![path.clone()],
            threads: vec![path],
            wakes: None,
        };
        let capture = read_capture(&files, &[(0, 200 * MS)]);
        for (kind, unread) in [
            ("stack", &capture.stacks.unread),
            ("cpu-clock", &capture.ran.unread),
            ("per-process", &capture.threads.unread),
        ] {
            assert_eq!(unread.len(), 1, "{kind}");
            assert!(
                unread[0].1.contains("not the monotonic one"),
                "{kind}: {}",
                unread[0].1
            );
        }
    }
}
