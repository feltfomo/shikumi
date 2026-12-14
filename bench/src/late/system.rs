//! the system-wide capture's switches a breakdown keeps: read within the late steps' windows, then
//! wider wherever a step's start or end is left uncovered.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use super::capture::{Capture, CaptureFiles, read_capture};
use super::script::Switch;
use super::thread::{MATCH_NS, Thread};
use super::{Stretch, Traced, observed_of};
use crate::perf_data::{Read, Rounds, Sample, Symbols};
use crate::user_symbols::UserSymbols;
use shikumi_parallel::rayon::prelude::*;

/// the system-wide capture as it's been read so far, so a breakdown can read more of it.
#[derive(Debug, Clone)]
pub(super) struct System {
    pub(super) read: Read,
    rounds: Rounds,
    symbols: Symbols,
    /// the user-space symbols of the files the capture's processes mapped, read once per file.
    user: Arc<UserSymbols>,
    /// the threads the traces name, whose switches are kept whatever their names.
    threads: BTreeSet<i64>,
}

/// how far before a late step its window starts: far enough back that the step's worker switched
/// on or off its CPU in it, so its state at the step's allowed moment is read, not guessed.
const LEAD_NS: u64 = 100_000_000;

/// the system-wide capture's switches within `windows`, each named by its task's command and its
/// kernel frames by `kallsyms`, this boot's symbols, kept as [`Kept`] keeps them; and the capture
/// as read, to read more of.
pub(super) fn system_switches(
    file: &Path,
    windows: &[(u64, u64)],
    threads: &BTreeSet<i64>,
    kallsyms: &Path,
) -> Result<(System, Vec<Switch>), String> {
    let (read, rounds) = crate::perf_data::read(file, windows)?;
    let symbols = Symbols::read(kallsyms)?;
    symbols.check(read.kernel_text)?;
    // a read keeps every mapping record whatever its windows, so widening finds no new file.
    let user = Arc::new(UserSymbols::of(&read.mappings));
    let switches = switches_of(&read, &symbols, &user, threads);
    Ok((
        System {
            read,
            rounds,
            symbols,
            user,
            threads: threads.clone(),
        },
        switches,
    ))
}

/// a read capture's samples as switches: each named by its task's command as its last COMM record
/// before it had it, its kernel frames by `symbols` and its user frames by `user`, kept as
/// [`Kept`] keeps them.
pub(super) fn switches_of(
    read: &Read,
    symbols: &Symbols,
    user: &UserSymbols,
    threads: &BTreeSet<i64>,
) -> Vec<Switch> {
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
    let mut kept = Kept::of(threads);
    for sample in &read.samples {
        kept.push(sample, named(sample.tid, sample.at_ns));
    }
    kept.done(symbols, user)
}

/// the samples of a system-wide capture a breakdown keeps, decided as they're read: every switch
/// of a thread a trace names, as a step started off the workers names its thread; of every thread
/// of a build's runtime, its workers and its blocking pool's, named
/// [`shikumi_parallel::RUNTIME_THREAD`], or, in a build from before workers, a `shikumi` process's
/// main thread; and the CPU's sample before each, which says when it came
/// on. only what's kept is made into a switch.
#[derive(Debug)]
struct Kept<'a> {
    threads: &'a BTreeSet<i64>,
    /// each CPU's latest sample, with its task's command.
    last: BTreeMap<u32, (&'a Sample, &'a str)>,
    /// each kept sample with its task's command, and whether its kernel frames are kept with it:
    /// a sample before a main thread's switch says only when that thread came on.
    kept: Vec<(&'a Sample, &'a str, bool)>,
}

impl<'a> Kept<'a> {
    fn of(threads: &'a BTreeSet<i64>) -> Self {
        Self {
            threads,
            last: BTreeMap::new(),
            kept: Vec::new(),
        }
    }

    fn push(&mut self, sample: &'a Sample, comm: &'a str) {
        if self.threads.contains(&sample.tid)
            || comm == shikumi_parallel::RUNTIME_THREAD
            || (comm == "shikumi" && sample.pid == sample.tid)
        {
            if let Some(&(before, before_comm)) = self.last.get(&sample.cpu) {
                self.kept.push((before, before_comm, false));
            }
            self.kept.push((sample, comm, true));
        }
        self.last.insert(sample.cpu, (sample, comm));
    }

    fn done(mut self, symbols: &Symbols, user: &UserSymbols) -> Vec<Switch> {
        // a main thread's switch is kept with its frames, and again without them as the next
        // switch's sample before it on that CPU: one sample, so the copy with its frames stays.
        self.kept
            .sort_by_key(|(sample, _, framed)| (sample.at_ns, sample.tid, sample.cpu, !framed));
        self.kept.dedup_by(|(later, ..), (kept, ..)| {
            (later.at_ns, later.tid, later.cpu) == (kept.at_ns, kept.tid, kept.cpu)
        });
        self.kept
            .into_par_iter()
            .map(|(sample, comm, framed)| {
                let (kernel, user) = match framed {
                    true => (
                        sample
                            .kernel
                            .iter()
                            .map(|ip| symbols.named(*ip).to_owned())
                            .collect(),
                        sample
                            .user
                            .iter()
                            .map(|ip| user.name(sample.pid, sample.at_ns, *ip))
                            .collect(),
                    ),
                    false => (Vec::new(), Vec::new()),
                };
                Switch {
                    comm: comm.to_owned(),
                    pid: sample.pid,
                    tid: sample.tid,
                    cpu: Some(sample.cpu),
                    at_ns: sample.at_ns,
                    kernel,
                    user,
                }
            })
            .collect()
    }
}

/// `files` read for `traced`'s late steps: within each step's window first, then wider wherever
/// that left a step's worker's state at its start or end unread.
pub(super) fn observe(
    traced: &[Traced],
    files: &CaptureFiles,
    kallsyms: &Path,
) -> Result<Capture, String> {
    let windows: Vec<(u64, u64)> = traced
        .iter()
        .flat_map(|build| {
            stretches(build)
                .into_iter()
                .map(|(ends, _)| window(build, ends))
        })
        .collect();
    let threads: BTreeSet<i64> = traced
        .iter()
        .flat_map(stretches)
        .filter_map(|(_, thread)| thread.map(i64::from))
        .collect();
    let mut capture = read_capture(files, &windows, &threads, kallsyms);
    widen(traced, &mut capture)?;
    // a wakeup lies inside the stretch off its CPU it ends, and a stretch is drawn only inside
    // one read window, so the wakeups the stretches need lie inside the windows read.
    capture.wakes = files
        .wakes
        .as_deref()
        .map(|file| super::wakes::read_wakes(file, &capture.decoded, kallsyms));
    Ok(capture)
}

/// a stretch as the capture is read for it: its ends, then the worker it's read on.
type ReadFor = ((u64, u64), Option<u32>);

/// each of `build`'s late steps, then each of its held polls, as the capture is read for it.
fn stretches(build: &Traced) -> Vec<ReadFor> {
    build
        .late
        .iter()
        .map(|late| (late.ends(), late.worker()))
        .chain(build.held.iter().map(|held| (held.ends(), held.worker())))
        .collect()
}

/// the stretch of the capture's clock a stretch's breakdown reads first.
fn window(build: &Traced, (lo, hi): (u64, u64)) -> (u64, u64) {
    (
        (build.start_ns + lo).saturating_sub(LEAD_NS),
        build.start_ns + hi + MATCH_NS,
    )
}

/// how far past a step's window its first widening reads; each widening after reads twice as far.
const WIDEN_NS: u64 = 10_000_000;

/// reads more of the system-wide capture around each late step whose worker's stretches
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
    let each: Vec<Vec<ReadFor>> = traced.iter().map(stretches).collect();
    // how far each stretch's window has been read past, before it and after it.
    let mut reach: Vec<Vec<(u64, u64)>> = each
        .iter()
        .map(|stretches| vec![(0, 0); stretches.len()])
        .collect();
    loop {
        let short: Vec<Vec<(bool, bool)>> = traced
            .par_iter()
            .zip(&each)
            .map(|(build, stretches)| {
                // a late step is read on the worker that started it, a held poll on the worker
                // it held.
                let mut threads = BTreeMap::new();
                stretches
                    .iter()
                    .map(|&(ends, worker)| {
                        threads
                            .entry(worker)
                            .or_insert_with(|| observed_of(build, Some(capture), worker).thread)
                            .as_ref()
                            .map_or((false, false), |t| short_of(t, ends))
                    })
                    .collect()
            })
            .collect();
        let mut more = Vec::new();
        for (((build, stretches), short), reach) in
            traced.iter().zip(&each).zip(&short).zip(&mut reach)
        {
            // a worker lives inside its build's process, so nothing past the build's
            // ends can hold its state.
            let floor = build.start_ns.max(first_ns);
            let ceiling = (build.start_ns + build.end_ns + MATCH_NS).min(last_ns);
            for ((&(ends, _), &(start, end)), (back, ahead)) in
                stretches.iter().zip(short).zip(reach.iter_mut())
            {
                let (from, to) = window(build, ends);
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
        capture.switches = Ok(switches_of(
            &system.read,
            &system.symbols,
            &system.user,
            &system.threads,
        ));
        capture.timing.widenings += 1;
    }
    capture.timing.widened = started.elapsed();
    capture.system = Some(system);
    Ok(())
}

/// whether `thread`'s stretches leave the start of a stretch with these ends, and its end,
/// uncovered.
fn short_of(thread: &Thread, (lo, hi): (u64, u64)) -> (bool, bool) {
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
    use crate::late::breakdown::{Observed, Part, Unobserved, break_down};
    use crate::late::fixtures::{MS, late, thread_of, traced};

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
            user: Vec::new(),
            addr: None,
        };
        let samples = [
            sample(9, 10, &[]),
            sample(7, 30, &[0x1010, 0x1020]),
            sample(9, 40, &[]),
            sample(7, 60, &[0x1010, 0x1020]),
            sample(7, 70, &[0x1010, 0x1020]),
        ];
        let none = BTreeSet::new();
        let mut kept = Kept::of(&none);
        for sample in &samples {
            kept.push(sample, if sample.tid == 7 { "shikumi" } else { "other" });
        }
        let observed = Observed {
            parks: None,
            thread: Some(thread_of(&kept.done(&symbols, &UserSymbols::of(&[])), 7, 0)),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(10, 70)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [
                (Part::Running, 50 * MS),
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
            let switches = switches_of(
                &read,
                &symbols,
                &UserSymbols::of(&read.mappings),
                &BTreeSet::new(),
            );
            let observed = Observed {
                parks: None,
                thread: Some(Thread::of_within(&switches, 7, 0, &windows, &read.losses)),
                without: Unobserved::OutsideCapture,
                locks: Vec::new(),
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
                .any(|(part, _)| matches!(part, Part::Running)),
            "the planted capture's running stretches didn't come back: {whole:?}"
        );
        for pieces in [3, 8, 40] {
            assert_eq!(parts(pieces), whole, "{pieces} pieces");
        }
    }

    // a late step whose worker switched in inside its window but switched out again only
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
        let build = traced((0, 500 * MS), vec![late(40, 60)]);
        let files = CaptureFiles {
            switches: Some(system),
            wakes: None,
        };
        let capture = observe(std::slice::from_ref(&build), &files, &kallsyms).unwrap();
        let broken = &break_down(&build.late, &observed_of(&build, Some(&capture), None))[0];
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

    // a poll that held its worker is broken down over that worker as a late step on it is, set on
    // its task's step where one covers the hold and between its steps where none does: thread 7 is
    // a runtime worker of process 5, named as the runtime names its workers, switched out in a
    // futex wait across a held line under its task's `state` span and a late step it started, and
    // on its CPU again across a held line after that span. the futex wait's user frames name the
    // function that called it, from the symbol table of this test binary, mapped where it is in
    // this process. the capture is switches alone, laid out as perf 7.3.1 records `-e
    // context-switches -c 1 -g -k CLOCK_MONOTONIC`, whose `perf evlist -v` gives the switches
    // IP|TID|TIME|CALLCHAIN|CPU|IDENTIFIER with no `exclude_callchain_user`, and the dummy event
    // that carries the COMM and MMAP2 records IP|TID|TIME|CPU|IDENTIFIER, so a worker's name is a
    // COMM record whose pid isn't its tid.
    #[test]
    fn a_worker_s_held_poll_and_late_step_are_broken_down_over_its_switches() {
        use crate::perf_data::tests::{
            file, mapped, named, round, switch_region, thread_named, thread_switch,
        };
        use crate::user_symbols::tests::{marker, marker_mapping};
        let directory = tempfile::tempdir().unwrap();
        let held_in = marker_mapping(5);
        let mut records = vec![
            mapped(0x1000),
            switch_region(
                5,
                1,
                (held_in.start, held_in.len, held_in.pgoff),
                held_in.id.unwrap(),
                &held_in.file,
            ),
            named(5, 0, "shikumi"),
            thread_named(5, 7, 1, shikumi_parallel::RUNTIME_THREAD),
            named(9, 0, "other"),
        ];
        // the worker's switch-out at 20 ms was called from `marker`, as its user frames say.
        let called_from = [marker as fn() -> u64 as usize as u64 + 1];
        for (tid, at_ms) in [(9u32, 10u64), (7, 20), (9, 30), (9, 200), (7, 400)] {
            let (pid, chain): (u32, (&[u64], &[u64])) = match (tid, at_ms) {
                (7, 20) => (5, (&[0x1010], &called_from)),
                (7, _) => (5, (&[0x1010], &[])),
                _ => (9, (&[], &[])),
            };
            records.push(thread_switch(pid, tid, 0, at_ms * MS, chain));
            records.push(round());
        }
        let futex = || {
            Part::Off(
                "futex_wait, called from shikumi_bench::user_symbols::tests::marker".to_owned(),
            )
        };
        let system = directory.path().join("system.data");
        std::fs::write(&system, file(&records)).unwrap();
        let kallsyms = directory.path().join("kallsyms");
        std::fs::write(
            &kallsyms,
            "0000000000001000 T _text\n0000000000001010 t futex_wait\n",
        )
        .unwrap();
        let span = shikumi_trace::Span::new(
            shikumi_trace::Step::State,
            None,
            30 * MS,
            70 * MS,
            vec![shikumi_trace::Release::Start],
        )
        .unwrap()
        .with_task(Some(1));
        let held = shikumi_trace::WaitLine::new(
            shikumi_trace::WaitKind::Held,
            None,
            None,
            (40 * MS, 40 * MS, 60 * MS),
        )
        .unwrap()
        .with_task(Some(1))
        .with_thread(Some(7));
        let between = shikumi_trace::WaitLine::new(
            shikumi_trace::WaitKind::Held,
            None,
            None,
            (200 * MS, 200 * MS, 300 * MS),
        )
        .unwrap()
        .with_task(Some(1))
        .with_thread(Some(7));
        let build = Traced {
            held: shikumi_trace::held_stretches(&[span], &[], &[held, between]),
            ..traced(
                (0, 500 * MS),
                vec![shikumi_trace::Late {
                    worker: Some(7),
                    ..late(100, 150)
                }],
            )
        };
        assert_eq!(
            build.held.len(),
            2,
            "a held line on its worker was left out"
        );
        let files = CaptureFiles {
            switches: Some(system),
            wakes: None,
        };
        let capture = observe(std::slice::from_ref(&build), &files, &kallsyms).unwrap();
        let late_parts: Vec<(Part, u64)> =
            crate::late::broken_by_worker(&build, &build.late, Some(&capture))[0]
                .parts
                .clone()
                .into_iter()
                .collect();
        assert_eq!(
            late_parts,
            [(futex(), 50 * MS)],
            "the late step on the worker"
        );
        let broken = crate::late::broken_by_worker(&build, &build.held, Some(&capture));
        let parts: Vec<Vec<(Part, u64)>> = broken
            .iter()
            .map(|held| held.parts.clone().into_iter().collect())
            .collect();
        assert_eq!(
            parts,
            [vec![(futex(), 20 * MS)], vec![(Part::Running, 100 * MS)]],
            "the held polls on the worker, under its task's step and between its steps"
        );
        let report = crate::late::render(
            &[crate::late::Build {
                row: "cold".to_owned(),
                candidate: "c".to_owned(),
                round: 0,
                steps: Vec::new(),
                admission: crate::late::Admission::default(),
                timeline: crate::late::Timeline::of(&[], &[]),
                on_cpu: None,
                held: broken,
                held_on_cpu: None,
                starts: crate::late::Starts::default(),
            }],
            Some(&capture),
        );
        assert!(
            report.contains("every poll that held its worker")
                && report.contains("on span 0 (state)")
                && report.contains("between its task's steps"),
            "{report}"
        );
    }

    // a stretch spent waiting on a lock names who held it: worker 7 waits in a futex, called from
    // `marker`, and worker 8 of the same process switched out inside `marker` too, in a thread
    // spawn's `kernel_clone`, not waiting itself, over the same stretch. the report names thread 8
    // as the holder, inside `marker`, in `kernel_clone`, with the user frames it was called from,
    // which say whose call it was; thread 9, another process's, in no lock, isn't named. worker 7
    // waits in `marker` again later, where no thread switches out inside it, and the report says
    // it looked and found none.
    #[test]
    fn a_lock_waited_on_is_named_with_the_thread_that_held_it() {
        use crate::perf_data::tests::{
            file, mapped, named, round, switch_region, thread_named, thread_switch,
        };
        use crate::user_symbols::tests::{marker, marker_mapping};
        let directory = tempfile::tempdir().unwrap();
        let held_in = marker_mapping(5);
        let mut records = vec![
            mapped(0x1000),
            switch_region(
                5,
                1,
                (held_in.start, held_in.len, held_in.pgoff),
                held_in.id.unwrap(),
                &held_in.file,
            ),
            named(5, 0, "shikumi"),
            thread_named(5, 7, 1, shikumi_parallel::RUNTIME_THREAD),
            thread_named(5, 8, 1, shikumi_parallel::RUNTIME_THREAD),
            named(9, 0, "other"),
        ];
        let inside = [marker as fn() -> u64 as usize as u64 + 1];
        for (tid, at_ms) in [
            (9u32, 10u64),
            (7, 30),
            (9, 32),
            (8, 35),
            (9, 200),
            (7, 400),
            (8, 410),
        ] {
            let (pid, chain): (u32, (&[u64], &[u64])) = match (tid, at_ms) {
                (7, 30) | (7, 400) => (5, (&[0x1010], &inside)),
                (8, 35) => (5, (&[0x1020], &inside)),
                (9, _) => (9, (&[], &[])),
                _ => (5, (&[], &[])),
            };
            records.push(thread_switch(pid, tid, 0, at_ms * MS, chain));
            records.push(round());
        }
        let system = directory.path().join("system.data");
        std::fs::write(&system, file(&records)).unwrap();
        let kallsyms = directory.path().join("kallsyms");
        std::fs::write(
            &kallsyms,
            "0000000000001000 T _text\n0000000000001010 t futex_wait\n\
             0000000000001020 t kernel_clone\n",
        )
        .unwrap();
        let build = traced(
            (0, 500 * MS),
            vec![
                shikumi_trace::Late {
                    worker: Some(7),
                    ..late(40, 60)
                },
                shikumi_trace::Late {
                    worker: Some(7),
                    ..late(395, 420)
                },
            ],
        );
        let files = CaptureFiles {
            switches: Some(system),
            wakes: None,
        };
        let capture = observe(std::slice::from_ref(&build), &files, &kallsyms).unwrap();
        let steps = crate::late::broken_by_worker(&build, &build.late, Some(&capture));
        let report = crate::late::render(
            &[crate::late::Build {
                row: "cold".to_owned(),
                candidate: "c".to_owned(),
                round: 0,
                steps,
                admission: crate::late::Admission::default(),
                timeline: crate::late::Timeline::of(&[], &[]),
                on_cpu: None,
                held: Vec::new(),
                held_on_cpu: None,
                starts: crate::late::Starts::default(),
            }],
            Some(&capture),
        );
        assert!(
            report.contains(
                "held by thread 8 inside shikumi_bench::user_symbols::tests::marker, switched out \
                 at 35.000 ms in kernel_clone, called from \
                 shikumi_bench::user_symbols::tests::marker"
            ) && !report.contains("held by thread 9")
                && report.contains(
                    "no holder switched out inside shikumi_bench::user_symbols::tests::marker"
                ),
            "{report}"
        );
    }

    // a late step started on a thread of the build's process that isn't a runtime worker, here
    // one named `shikumi-output`, is read on that thread as the trace names it: its switches are
    // kept though its name isn't the runtime's, and the step reads as the futex wait it spent off
    // its CPU in, not as outside the capture.
    #[test]
    fn a_step_started_off_the_workers_is_broken_down_on_the_thread_that_started_it() {
        use crate::perf_data::tests::{file, mapped, named, round, thread_named, thread_switch};
        let directory = tempfile::tempdir().unwrap();
        let mut records = vec![
            mapped(0x1000),
            named(5, 0, "shikumi"),
            thread_named(5, 11, 1, "shikumi-output"),
            named(9, 0, "other"),
        ];
        for (tid, at_ms) in [(9u32, 10u64), (11, 20), (9, 30), (9, 200), (11, 400)] {
            let (pid, chain): (u32, (&[u64], &[u64])) = match tid {
                11 => (5, (&[0x1010], &[])),
                _ => (9, (&[], &[])),
            };
            records.push(thread_switch(pid, tid, 0, at_ms * MS, chain));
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
        let build = traced(
            (0, 500 * MS),
            vec![shikumi_trace::Late {
                worker: Some(11),
                ..late(100, 150)
            }],
        );
        let files = CaptureFiles {
            switches: Some(system),
            wakes: None,
        };
        let capture = observe(std::slice::from_ref(&build), &files, &kallsyms).unwrap();
        let parts: Vec<(Part, u64)> =
            crate::late::broken_by_worker(&build, &build.late, Some(&capture))[0]
                .parts
                .clone()
                .into_iter()
                .collect();
        assert_eq!(parts, [(Part::Off("futex_wait".to_owned()), 50 * MS)]);
    }

    // a stretch a worker spent off its CPU is named by the wakeup that ended it, the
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
        let build = traced((0, 100 * MS), vec![late(10, 70)]);
        let parts = |wakes: Option<PathBuf>| {
            let files = CaptureFiles {
                switches: Some(system.clone()),
                wakes,
            };
            let capture = observe(std::slice::from_ref(&build), &files, &kallsyms).unwrap();
            let broken = &break_down(&build.late, &observed_of(&build, Some(&capture), None))[0];
            assert_eq!(broken.remainder_ns, 0);
            broken
                .parts
                .iter()
                .map(|(part, ns)| (part.to_string(), *ns))
                .collect::<Vec<_>>()
        };
        let running = ("running on its CPU".to_owned(), 20 * MS);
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
        let build = traced((0, 100 * MS), vec![late(10, 80)]);
        let files = CaptureFiles {
            switches: Some(system),
            wakes: None,
        };
        let capture = observe(std::slice::from_ref(&build), &files, &kallsyms).unwrap();
        let broken = &break_down(&build.late, &observed_of(&build, Some(&capture), None))[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [
                (Part::Running, 20 * MS),
                (Part::Off("futex_wait".to_owned()), 10 * MS),
            ],
            "the stretch from 10 ms to 50 ms on CPU 0 holds its lost records"
        );
        assert_eq!(broken.remainder_ns, 40 * MS);
    }
}
