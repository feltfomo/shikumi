//! the system-wide capture's switches a breakdown keeps: read within the late steps' windows, then
//! wider wherever a step's start or end is left uncovered.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::Late;

use super::capture::{Capture, CaptureFiles, read_capture_named};
use super::script::Switch;
use super::thread::{MATCH_NS, Thread};
use super::{Traced, observed_of};
use crate::perf_data::{Read, Rounds, Sample, Symbols};

/// the system-wide capture as it's been read so far, so a breakdown can read more of it.
#[derive(Debug, Clone)]
pub(super) struct System {
    pub(super) read: Read,
    rounds: Rounds,
    symbols: Symbols,
}

/// how far before a late step its window starts: far enough back that the runtime thread switched
/// on or off its CPU in it, so its state at the step's allowed moment is read, not guessed.
const LEAD_NS: u64 = 100_000_000;

/// the system-wide capture's switches within `windows`, each named by its task's command and its
/// kernel frames by `kallsyms`, this boot's symbols, kept as [`Kept`] keeps them; and the capture
/// as read, to read more of.
pub(super) fn system_switches(
    file: &Path,
    windows: &[(u64, u64)],
    kallsyms: &Path,
) -> Result<(System, Vec<Switch>), String> {
    let (read, rounds) = crate::perf_data::read(file, windows)?;
    let text = std::fs::read_to_string(kallsyms)
        .map_err(|e| format!("reading {}: {e}", kallsyms.display()))?;
    let symbols = Symbols::of(&text)?;
    symbols.check(read.kernel_text)?;
    let switches = switches_of(&read, &symbols);
    Ok((
        System {
            read,
            rounds,
            symbols,
        },
        switches,
    ))
}

/// a read capture's samples as switches: each named by its task's command as its last COMM record
/// before it had it, and its kernel frames by `symbols`, kept as [`Kept`] keeps them.
pub(super) fn switches_of(read: &Read, symbols: &Symbols) -> Vec<Switch> {
    let mut comms: BTreeMap<i64, Vec<(u64, &str)>> = BTreeMap::new();
    for comm in &read.comms {
        comms
            .entry(comm.tid)
            .or_default()
            .push((comm.at_ns, comm.comm.as_str()));
    }
    let named = |tid: i64, at: u64| -> &str {
        comms
            .get(&tid)
            .and_then(|names| {
                let k = names.partition_point(|(from, _)| *from <= at);
                (k > 0).then(|| names[k - 1].1)
            })
            .unwrap_or("")
    };
    let mut kept = Kept::default();
    for sample in &read.samples {
        kept.push(sample, named(sample.tid, sample.at_ns));
    }
    kept.done(symbols)
}

/// the samples of a system-wide capture a breakdown keeps, decided as they're read: every switch
/// of a `shikumi` process's main thread, and the CPU's sample before each, which says when it came
/// on. only what's kept is made into a switch.
#[derive(Debug, Default)]
struct Kept<'a> {
    /// each CPU's latest sample, with its task's command.
    last: BTreeMap<u32, (&'a Sample, &'a str)>,
    /// each kept sample with its task's command, and whether its kernel frames are kept with it:
    /// a sample before a main thread's switch says only when that thread came on.
    kept: Vec<(&'a Sample, &'a str, bool)>,
}

impl<'a> Kept<'a> {
    fn push(&mut self, sample: &'a Sample, comm: &'a str) {
        if comm == "shikumi" && sample.pid == sample.tid {
            if let Some(&(before, before_comm)) = self.last.get(&sample.cpu) {
                self.kept.push((before, before_comm, false));
            }
            self.kept.push((sample, comm, true));
        }
        self.last.insert(sample.cpu, (sample, comm));
    }

    fn done(mut self, symbols: &Symbols) -> Vec<Switch> {
        // a main thread's switch is kept with its frames, and again without them as the next
        // switch's sample before it on that CPU: one sample, so the copy with its frames stays.
        self.kept
            .sort_by_key(|(sample, _, framed)| (sample.at_ns, sample.tid, sample.cpu, !framed));
        self.kept.dedup_by(|(later, ..), (kept, ..)| {
            (later.at_ns, later.tid, later.cpu) == (kept.at_ns, kept.tid, kept.cpu)
        });
        self.kept
            .into_iter()
            .map(|(sample, comm, framed)| Switch {
                comm: comm.to_owned(),
                pid: sample.pid,
                tid: sample.tid,
                cpu: Some(sample.cpu),
                at_ns: sample.at_ns,
                kernel: match framed {
                    true => sample
                        .kernel
                        .iter()
                        .map(|ip| symbols.name(*ip).unwrap_or("[unknown]").to_owned())
                        .collect(),
                    false => Vec::new(),
                },
                user: Vec::new(),
            })
            .collect()
    }
}

/// `files` read for `traced`'s late steps: within each step's window first, then wider wherever
/// that left the runtime thread's state at a step's start or end unread.
pub(super) fn observe(
    traced: &[Traced],
    files: &CaptureFiles,
    kallsyms: &Path,
) -> Result<Capture, String> {
    let windows: Vec<(u64, u64)> = traced
        .iter()
        .flat_map(|build| build.late.iter().map(|step| window(build, step)))
        .collect();
    let mut capture = read_capture_named(files, &windows, kallsyms);
    widen(traced, &mut capture)?;
    // a wakeup lies inside the stretch off its CPU it ends, and a stretch is drawn only inside
    // one read window, so the wakeups the stretches need lie inside the windows read.
    capture.wakes = files
        .wakes
        .as_deref()
        .map(|file| super::wakes::read_wakes(file, &capture.decoded, kallsyms));
    Ok(capture)
}

/// the stretch of the capture's clock a late step's breakdown reads first.
fn window(build: &Traced, step: &Late) -> (u64, u64) {
    (
        (build.start_ns + step.allowed_ns).saturating_sub(LEAD_NS),
        build.start_ns + step.at_ns.max(step.allowed_ns) + MATCH_NS,
    )
}

/// how far past a step's window its first widening reads; each widening after reads twice as far.
const WIDEN_NS: u64 = 10_000_000;

/// reads more of the system-wide capture around each late step whose runtime thread's stretches
/// don't cover its start or its end, until they do or the step's build is read to its ends. a
/// switch-out only says when its thread came on its CPU through the CPU's sample before it, and
/// only says how long it was off through its next switch-out, so a thread's state at a moment is
/// in the capture only as far as its next switch, which can lie any distance past a window. each
/// read walks only the rounds that hold the new stretch of time.
fn widen(traced: &[Traced], capture: &mut Capture) -> Result<(), String> {
    let Some(mut system) = capture.system.take() else {
        return Ok(());
    };
    let Some((first_ns, last_ns)) = system.rounds.span() else {
        capture.system = Some(system);
        return Ok(());
    };
    let started = Instant::now();
    // how far each step's window has been read past, before it and after it.
    let mut reach: Vec<Vec<(u64, u64)>> = traced
        .iter()
        .map(|build| vec![(0, 0); build.late.len()])
        .collect();
    loop {
        let short: Vec<Vec<(bool, bool)>> = traced
            .par_iter()
            .map(|build| {
                let thread = observed_of(build, Some(capture)).thread;
                build
                    .late
                    .iter()
                    .map(|step| {
                        thread
                            .as_ref()
                            .map_or((false, false), |t| short_of(t, step))
                    })
                    .collect()
            })
            .collect();
        let mut more = Vec::new();
        for ((build, short), reach) in traced.iter().zip(&short).zip(&mut reach) {
            // the runtime thread lives inside its build's process, so nothing past the build's
            // ends can hold its state.
            let floor = build.start_ns.max(first_ns);
            let ceiling = (build.start_ns + build.end_ns + MATCH_NS).min(last_ns);
            for ((step, &(start, end)), (back, ahead)) in
                build.late.iter().zip(short).zip(reach.iter_mut())
            {
                let (from, to) = window(build, step);
                if start {
                    let read_to = from.saturating_sub(*back);
                    let want = from.saturating_sub((*back * 2).max(WIDEN_NS)).max(floor);
                    if want < read_to {
                        more.push((want, read_to));
                        *back = from - want;
                    }
                }
                if end {
                    let read_from = to + *ahead;
                    let want = (to + (*ahead * 2).max(WIDEN_NS)).min(ceiling);
                    if want > read_from {
                        more.push((read_from, want));
                        *ahead = want - to;
                    }
                }
            }
        }
        if more.is_empty() {
            break;
        }
        let extra = system.rounds.read(&more)?;
        system.read.samples.extend(extra.samples);
        system.read.samples.sort_by_key(|s| (s.at_ns, s.cpu, s.tid));
        system.read.samples.dedup();
        system.read.comms.extend(extra.comms);
        system.read.comms.sort_by_key(|c| c.at_ns);
        system.read.comms.dedup();
        more.extend_from_slice(&capture.decoded);
        capture.decoded = crate::perf_data::merged(&more);
        capture.switches = Ok(switches_of(&system.read, &system.symbols));
        capture.timing.widenings += 1;
    }
    capture.timing.widened = started.elapsed();
    capture.system = Some(system);
    Ok(())
}

/// whether `thread`'s stretches leave `step`'s start, and its end, uncovered.
fn short_of(thread: &Thread, step: &Late) -> (bool, bool) {
    let (lo, hi) = (step.allowed_ns, step.at_ns.max(step.allowed_ns));
    let start = !thread
        .stretches
        .iter()
        .any(|(from, to, _)| *from <= lo && lo < *to);
    let end = !thread
        .stretches
        .iter()
        .any(|(from, to, _)| *from < hi && hi <= *to);
    (start, end)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::late::breakdown::{Frame, Observed, Part, Unobserved, break_down};
    use crate::late::fixtures::{MS, late, thread_of};

    // a capture is kept as it's read: a main thread's switches and the CPU's sample before each,
    // once each, so its stretches on and off its CPU come out as the whole capture gives them,
    // whether another task ran between two of its switches or it switched out twice running.
    #[test]
    fn a_capture_kept_as_it_s_read_gives_the_thread_s_stretches() {
        let symbols = Symbols::of(
            "0000000000001000 T _text\n0000000000001010 t schedule\n0000000000001020 t futex_wait\n",
        )
        .unwrap();
        let sample = |tid: i64, at_ms: u64, kernel: &[u64]| Sample {
            pid: tid,
            tid,
            cpu: 0,
            at_ns: at_ms * MS,
            kernel: kernel.to_vec(),
        };
        let samples = [
            sample(9, 10, &[]),
            sample(7, 30, &[0x1010, 0x1020]),
            sample(9, 40, &[]),
            sample(7, 60, &[0x1010, 0x1020]),
            sample(7, 70, &[0x1010, 0x1020]),
        ];
        let mut kept = Kept::default();
        for sample in &samples {
            kept.push(sample, if sample.tid == 7 { "shikumi" } else { "other" });
        }
        let observed = Observed {
            parks: None,
            thread: Some(thread_of(&kept.done(&symbols), 7, 0)),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
            counts: false,
        };
        let broken = &break_down(&[late(10, 70)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [
                (Part::Running(Frame::StacksNotKept), 50 * MS),
                (Part::Off("futex_wait".to_owned()), 10 * MS),
            ]
        );
        assert_eq!(broken.remainder_ns, 0);
    }

    // a capture's switches read in one piece or cut into many give the same parts in the same
    // order: the cut changes nothing the breakdown reads.
    #[test]
    fn a_capture_cut_into_pieces_breaks_down_as_it_does_whole() {
        use crate::perf_data::tests::{file, named, round, switch as raw};
        let mut records = vec![named(7, 0, "shikumi"), named(9, 0, "other")];
        for k in 0..300u64 {
            let at = 1_000_000 * k;
            records.push(raw(9, (k % 3) as u32, at, &[]));
            records.push(raw(
                7,
                (k % 3) as u32,
                at + 400_000,
                &[if k % 2 == 0 { 0x20 } else { 0x40 }],
            ));
            if k % 5 == 0 {
                records.push(round());
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("system.data");
        std::fs::write(&path, file(&records)).unwrap();
        let symbols = Symbols::of(
            "0000000000000010 T _text\n0000000000000020 t futex_wait\n0000000000000040 t do_epoll_wait\n",
        )
        .unwrap();
        let windows = [(0, 300 * MS)];
        let steps = [late(10, 250)];
        let parts = |pieces: usize| {
            let read = crate::perf_data::read_split(&path, &windows, pieces)
                .unwrap()
                .0;
            let switches = switches_of(&read, &symbols);
            let observed = Observed {
                parks: None,
                thread: Some(Thread::of_within(&switches, 7, 0, &windows, &read.losses)),
                without: Unobserved::OutsideCapture,
                locks: Vec::new(),
                counts: false,
            };
            let broken = break_down(&steps, &observed);
            broken
                .iter()
                .map(|b| {
                    (
                        b.parts.clone().into_iter().collect::<Vec<_>>(),
                        b.remainder_ns,
                    )
                })
                .collect::<Vec<_>>()
        };
        let whole = parts(1);
        assert!(
            whole[0]
                .0
                .iter()
                .any(|(part, _)| matches!(part, Part::Running(_))),
            "the planted capture's running stretches didn't come back: {whole:?}"
        );
        for pieces in [3, 8, 40] {
            assert_eq!(parts(pieces), whole, "{pieces} pieces");
        }
    }

    // a late step whose runtime thread switched in inside its window but switched out again only
    // well past it is read further until that switch-out is, so the step is covered and none of it
    // is outside the switch records.
    #[test]
    fn a_thread_whose_next_switch_lies_past_the_window_is_read_until_it_does() {
        use crate::perf_data::tests::{file, mapped, named, round, switch as raw};
        let directory = tempfile::tempdir().unwrap();
        let mut records = vec![mapped(0x1000), named(7, 0, "shikumi"), named(9, 0, "other")];
        for (tid, at_ms) in [(9u32, 10u64), (7, 20), (9, 30), (9, 200), (7, 400)] {
            let kernel: &[u64] = if tid == 7 { &[0x1010] } else { &[] };
            records.push(raw(tid, 0, at_ms * MS, kernel));
            records.push(round());
        }
        let system = directory.path().join("system.data");
        std::fs::write(&system, file(&records)).unwrap();
        let kallsyms = directory.path().join("kallsyms");
        std::fs::write(
            &kallsyms,
            "0000000000001000 T _text\n0000000000001010 t futex_wait\n",
        )
        .unwrap();
        let build = Traced {
            row: "cold".to_owned(),
            candidate: "c".to_owned(),
            round: 0,
            counted: false,
            lines: Vec::new(),
            start_ns: 0,
            end_ns: 500 * MS,
            late: vec![late(40, 60)],
        };
        let files = CaptureFiles {
            perf: PathBuf::from("/nonexistent/perf"),
            switches: Some(system),
            stacks: Vec::new(),
            cpu: Vec::new(),
            threads: Vec::new(),
            wakes: None,
        };
        let capture = observe(std::slice::from_ref(&build), &files, &kallsyms).unwrap();
        let broken = &break_down(&build.late, &observed_of(&build, Some(&capture)))[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [(Part::Off("futex_wait".to_owned()), 20 * MS)],
            "the thread was off its CPU from its switch-out at 20 ms until the CPU's sample at \
             200 ms before its next switch-out at 400 ms"
        );
        assert_eq!(broken.remainder_ns, 0);
        assert!(
            capture.timing.widenings > 0,
            "nothing was read past the window"
        );
    }

    // a stretch the runtime thread spent off its CPU is named by the wakeup that ended it, the
    // task that woke it and that task's kernel path, until the wakeup, and is the waker's runnable
    // part from then until the thread had its CPU back. without a wakeup capture the same stretch
    // is its kernel chain alone, and with one that recorded no wakeup of it inside, it says so.
    #[test]
    fn a_stretch_off_its_cpu_is_named_by_the_wakeup_that_ended_it() {
        use crate::perf_data::tests::{
            file, mapped, named, round, switch as raw, thread_named, wakes_file, waking,
        };
        let directory = tempfile::tempdir().unwrap();
        let mut records = vec![mapped(0x1000), named(7, 0, "shikumi"), named(9, 0, "other")];
        for (tid, at_ms) in [(9u32, 10u64), (7, 20), (9, 60), (7, 80)] {
            let kernel: &[u64] = if tid == 7 { &[0x1010] } else { &[] };
            records.push(raw(tid, 0, at_ms * MS, kernel));
            records.push(round());
        }
        let system = directory.path().join("system.data");
        std::fs::write(&system, file(&records)).unwrap();
        let kallsyms = directory.path().join("kallsyms");
        std::fs::write(
            &kallsyms,
            "0000000000001000 T _text\n0000000000001010 t futex_wait\n\
             0000000000001020 t try_to_wake_up\n0000000000001030 t futex_wake\n\
             0000000000001040 t do_futex\n",
        )
        .unwrap();
        let wakes = |woken: bool| {
            let mut records = vec![
                mapped(0x1000),
                thread_named(7, 8, 0, "tokio-rt-worker"),
                waking((9, 9), 9, 1, 15 * MS, &[0x1020]),
            ];
            if woken {
                records.push(waking((7, 8), 7, 2, 50 * MS, &[0x1020, 0x1030, 0x1040]));
            }
            records.push(round());
            let path = directory.path().join(format!("wakes-{woken}.data"));
            std::fs::write(&path, wakes_file(&records)).unwrap();
            path
        };
        let build = Traced {
            row: "cold".to_owned(),
            candidate: "c".to_owned(),
            round: 0,
            counted: false,
            lines: Vec::new(),
            start_ns: 0,
            end_ns: 100 * MS,
            late: vec![late(10, 70)],
        };
        let parts = |wakes: Option<PathBuf>| {
            let files = CaptureFiles {
                perf: PathBuf::from("/nonexistent/perf"),
                switches: Some(system.clone()),
                stacks: Vec::new(),
                cpu: Vec::new(),
                threads: Vec::new(),
                wakes,
            };
            let capture = observe(std::slice::from_ref(&build), &files, &kallsyms).unwrap();
            let broken = &break_down(&build.late, &observed_of(&build, Some(&capture)))[0];
            assert_eq!(broken.remainder_ns, 0);
            broken
                .parts
                .iter()
                .map(|(part, ns)| (part.to_string(), *ns))
                .collect::<Vec<_>>()
        };
        let running = (
            "running, no capture of its stacks given".to_owned(),
            20 * MS,
        );
        assert_eq!(
            parts(Some(wakes(true))),
            [
                running.clone(),
                (
                    "off CPU in futex_wait, woken by tokio-rt-worker of its process in futex_wake \
                     <- do_futex"
                        .to_owned(),
                    30 * MS
                ),
                (
                    "woken by tokio-rt-worker of its process in futex_wake <- do_futex, waiting \
                     for its CPU back"
                        .to_owned(),
                    10 * MS
                ),
            ]
        );
        assert_eq!(
            parts(None),
            [
                running.clone(),
                ("off CPU in futex_wait".to_owned(), 40 * MS)
            ]
        );
        assert_eq!(
            parts(Some(wakes(false))),
            [
                running,
                (
                    "off CPU in futex_wait, no wakeup of it recorded".to_owned(),
                    40 * MS
                )
            ]
        );
    }

    // a running stretch over records its CPU's ring buffer lost isn't drawn, since a lost record
    // could be the thread's switch-out, so its time is the remainder; a stretch the loss lies
    // outside of is still drawn.
    #[test]
    fn a_stretch_over_lost_records_is_the_remainder_not_running() {
        use crate::perf_data::tests::{file, lost, mapped, named, round, switch as raw};
        let directory = tempfile::tempdir().unwrap();
        let mut records = vec![mapped(0x1000), named(7, 0, "shikumi"), named(9, 0, "other")];
        records.push(raw(9, 0, 10 * MS, &[]));
        records.push(round());
        // the kernel had no room on CPU 0 between the sample at 10 ms and the switch-out at 50 ms.
        records.push(lost(0, 50 * MS, 3));
        records.push(raw(7, 0, 50 * MS, &[0x1010]));
        records.push(round());
        records.push(raw(9, 0, 60 * MS, &[]));
        records.push(raw(7, 0, 80 * MS, &[0x1010]));
        records.push(round());
        let system = directory.path().join("system.data");
        std::fs::write(&system, file(&records)).unwrap();
        let kallsyms = directory.path().join("kallsyms");
        std::fs::write(
            &kallsyms,
            "0000000000001000 T _text\n0000000000001010 t futex_wait\n",
        )
        .unwrap();
        let build = Traced {
            row: "cold".to_owned(),
            candidate: "c".to_owned(),
            round: 0,
            counted: false,
            lines: Vec::new(),
            start_ns: 0,
            end_ns: 100 * MS,
            late: vec![late(10, 80)],
        };
        let files = CaptureFiles {
            perf: PathBuf::from("/nonexistent/perf"),
            switches: Some(system),
            stacks: Vec::new(),
            cpu: Vec::new(),
            threads: Vec::new(),
            wakes: None,
        };
        let capture = observe(std::slice::from_ref(&build), &files, &kallsyms).unwrap();
        let broken = &break_down(&build.late, &observed_of(&build, Some(&capture)))[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [
                (Part::Running(Frame::StacksNotKept), 20 * MS),
                (Part::Off("futex_wait".to_owned()), 10 * MS),
            ],
            "the stretch from 10 ms to 50 ms on CPU 0 holds its lost records"
        );
        assert_eq!(broken.remainder_ns, 40 * MS);
    }
}
