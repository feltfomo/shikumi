//! a job's system-wide perf capture as a breakdown reads it: its switch records within the late
//! steps' windows, and its wakeups, each kept as far as a breakdown uses it, or why it couldn't be
//! read.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::script::Switch;
use super::system::{System, system_switches};
use super::wakes::Wakes;

/// a system-wide perf capture a job kept, as far as a breakdown reads it.
#[derive(Debug, Clone)]
pub struct Capture {
    /// every switch of a build's workers inside the windows, as the system read keeps them, or why
    /// the capture couldn't be read. each comes with the CPU's sample before it, which is all a
    /// thread's stretches need of the rest.
    pub switches: Result<Vec<Switch>, String>,
    /// the windows the capture was read within, on its clock, merged where they meet: two read
    /// windows that overlap are one stretch of read time.
    pub decoded: Vec<(u64, u64)>,
    /// the wakeup capture's wakeups within the windows the switch capture was read in, or why it
    /// couldn't be read. none when no wakeup capture was given.
    pub wakes: Option<Result<Wakes, String>>,
    pub timing: Timing,
    pub(super) system: Option<System>,
}

/// how long a capture's reads took.
#[derive(Debug, Clone, Copy, Default)]
pub struct Timing {
    /// the capture's first read, within the late steps' windows.
    pub system: Duration,
    /// how many times the capture was read again past the first read's windows.
    pub widenings: usize,
    /// how long those reads took together.
    pub widened: Duration,
}

/// the files of a capture: a system-wide capture of context switches with kernel chains, and one
/// of scheduler wakeups with kernel chains, each on the monotonic clock.
#[derive(Debug, Clone)]
pub struct CaptureFiles {
    pub switches: Option<PathBuf>,
    /// on for some builds, it names what woke a worker waiting off its CPU.
    pub wakes: Option<PathBuf>,
}

/// reads `files` within `windows`, by [`crate::perf_data`], keeping the switches of `threads`
/// beside the runtime's, its kernel frames named from `kallsyms`.
pub(super) fn read_capture(
    files: &CaptureFiles,
    windows: &[(u64, u64)],
    threads: &BTreeSet<i64>,
    kallsyms: &Path,
) -> Capture {
    let started = Instant::now();
    let switches = files
        .switches
        .as_deref()
        .map(|file| system_switches(file, windows, threads, kallsyms));
    let (switches, system) = match switches {
        None => (Ok(Vec::new()), None),
        Some(Ok((system, switches))) => (Ok(switches), Some(system)),
        Some(Err(why)) => (Err(why), None),
    };
    Capture {
        switches,
        decoded: crate::perf_data::merged(windows),
        wakes: None,
        timing: Timing {
            system: started.elapsed(),
            ..Timing::default()
        },
        system,
    }
}
