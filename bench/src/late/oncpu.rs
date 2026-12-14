//! what a build's worker ran over each of its late steps, from a system-wide cpu-clock
//! capture sampled at a fixed period with kernel chains: each sample of the thread inside the
//! step's stretch is in the kernel, named by its whole kernel chain, or in the program, which
//! a kernel chain can't name further; the stretch no sample covers is the remainder.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use super::{Build, Stretch, Traced};
use crate::perf_data::{Comm, Read, Sample, Symbols};

/// one late step and what its worker's samples say it ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    /// the step, and its unit where it has one.
    pub step: String,
    /// from when its reasons let it start to when it did, in nanoseconds.
    pub late_ns: u64,
    /// samples in the kernel, by their whole kernel chain, most first.
    pub kernel: Vec<(String, usize)>,
    /// samples in the program.
    pub program: usize,
    /// the time the samples stand for: each sample is one period.
    pub covered_ns: u64,
}

impl Ran {
    /// the stretch no sample covers: off its CPU, or on it between two samples.
    pub fn remainder_ns(&self) -> u64 {
        self.late_ns.saturating_sub(self.covered_ns)
    }

    pub fn samples(&self) -> usize {
        self.kernel.iter().map(|(_, n)| n).sum::<usize>() + self.program
    }
}

/// a cpu-clock capture as the reading reads it: its samples within the late steps' stretches, the
/// main threads' names with when each took it, its kernel symbols and its period.
pub(super) struct Sampled {
    read: Read,
    symbols: Symbols,
    period_ns: u64,
}

/// reads the cpu-clock capture at `file` within every late step's stretch of `builds`, its kernel
/// frames named by `kallsyms`, this boot's symbols.
pub(super) fn sampled(file: &Path, builds: &[Traced], kallsyms: &Path) -> Result<Sampled, String> {
    let period_ns = crate::perf_data::sample_period(file)?;
    let windows: Vec<(u64, u64)> = builds
        .iter()
        .flat_map(|build| {
            build
                .late
                .iter()
                .map(Stretch::ends)
                .chain(build.held.iter().map(Stretch::ends))
                .map(|(lo, hi)| (build.start_ns + lo, build.start_ns + hi))
        })
        .collect();
    let (read, _) = crate::perf_data::read(file, &windows)?;
    let symbols = Symbols::read(kallsyms)?;
    symbols.check(read.kernel_text)?;
    Ok(Sampled {
        read,
        symbols,
        period_ns,
    })
}

/// the runtime thread of a build from before workers, its own process's: the `shikumi` main
/// thread that took that name last at or before its trace began. a `shikumi` process started
/// after it, such as its owner, isn't it.
fn own_thread(comms: &[Comm], start_ns: u64) -> Option<i64> {
    comms
        .iter()
        .filter(|comm| comm.comm == "shikumi" && comm.pid == comm.tid && comm.at_ns <= start_ns)
        .max_by_key(|comm| comm.at_ns)
        .map(|comm| comm.tid)
}

/// what the worker of each of `build`'s `stretches`, its late steps or its held polls, ran over
/// it, from `capture`.
pub(super) fn ran<S: Stretch>(
    build: &Traced,
    stretches: &[S],
    capture: &Sampled,
) -> Result<Vec<Ran>, String> {
    ran_in(
        build,
        stretches,
        &capture.read.comms,
        &capture.read.samples,
        &capture.symbols,
        capture.period_ns,
    )
}

fn ran_in<S: Stretch>(
    build: &Traced,
    stretches: &[S],
    comms: &[Comm],
    samples: &[Sample],
    symbols: &Symbols,
    period_ns: u64,
) -> Result<Vec<Ran>, String> {
    let main = own_thread(comms, build.start_ns);
    stretches
        .iter()
        .map(|late| {
            // a step is read on the worker that started it; one from before workers on the
            // build's one runtime thread, its process's main thread.
            let tid = match late.worker() {
                Some(worker) => i64::from(worker),
                None => main.ok_or_else(|| {
                    "the capture names no shikumi process started before the build's trace"
                        .to_owned()
                })?,
            };
            let (lo, hi) = late.ends();
            let (from, to) = (build.start_ns + lo, build.start_ns + hi);
            let mut kernel: BTreeMap<String, usize> = BTreeMap::new();
            let mut program = 0;
            for sample in crate::perf_data::within(samples, |sample| sample.at_ns, (from, to))
                .iter()
                .filter(|sample| sample.tid == tid)
            {
                if sample.kernel.is_empty() {
                    program += 1;
                    continue;
                }
                // the whole kernel chain, to where the thread entered the kernel, which says what
                // the kernel was doing for it.
                *kernel
                    .entry(symbols.chain(&sample.kernel, usize::MAX))
                    .or_default() += 1;
            }
            let mut kernel: Vec<(String, usize)> = kernel.into_iter().collect();
            kernel.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let samples = kernel.iter().map(|(_, n)| n).sum::<usize>() + program;
            Ok(Ran {
                step: late.doing(),
                late_ns: hi - lo,
                kernel,
                program,
                covered_ns: samples as u64 * period_ns,
            })
        })
        .collect()
}

/// each build's late steps, then its held polls, as their workers' samples name them, builds
/// with none left out.
pub fn render_on_cpu(builds: &[Build]) -> String {
    let mut out = ran_section(builds, "late step's worker ran", "late", |build| {
        &build.on_cpu
    });
    if builds.iter().any(|build| !build.held.is_empty()) {
        out.push_str(&ran_section(
            builds,
            "held poll's worker ran over its hold",
            "held",
            |build| &build.held_on_cpu,
        ));
    }
    out
}

/// what `pick` gives of each build, as samples name it, under a heading saying what `whose`
/// worker ran, each stretch's length called `what`.
fn ran_section(
    builds: &[Build],
    whose: &str,
    what: &str,
    pick: impl Fn(&Build) -> &Option<Result<Vec<Ran>, String>>,
) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let mut out = format!(
        "\nwhat each {whose}, from a cpu-clock capture: its samples in the kernel by their \
         kernel chain, to where the thread entered the kernel, or in the program; the stretch no \
         sample covers, off its CPU or between samples, is the remainder:\n"
    );
    for build in builds {
        let Some(ran) = pick(build) else {
            continue;
        };
        let name = format!("{} {} round {}", build.row, build.candidate, build.round);
        match ran {
            Err(why) => writeln!(out, "{name}: not read: {why}").unwrap(),
            Ok(ran) => {
                for step in ran {
                    let kernel: Vec<String> = step
                        .kernel
                        .iter()
                        .map(|(frames, n)| format!("{n} in {frames}"))
                        .collect();
                    writeln!(
                        out,
                        "{name}, {}: {:.3} ms {what}; {} samples, {:.3} ms: kernel {}{}{}, \
                         program {}; remainder {:.3} ms",
                        step.step,
                        ms(step.late_ns),
                        step.samples(),
                        ms(step.covered_ns),
                        step.samples() - step.program,
                        if kernel.is_empty() { "" } else { " (" },
                        if kernel.is_empty() {
                            String::new()
                        } else {
                            kernel.join("; ") + ")"
                        },
                        step.program,
                        ms(step.remainder_ns()),
                    )
                    .unwrap();
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::late::fixtures::{MS, late, traced};

    const KALLSYMS: &str = "ffffffff81000000 T _text\nffffffff81001000 T clear_page_erms\n\
                            ffffffff81002000 T do_anonymous_page\nffffffff81003000 T handle_mm_fault\n\
                            ffffffff81004000 T exc_page_fault\nffffffff81005000 T asm_exc_page_fault\n";

    fn sample(tid: i64, at_ms: u64, kernel: &[u64]) -> Sample {
        Sample {
            pid: tid,
            tid,
            cpu: 0,
            at_ns: at_ms * MS,
            kernel: kernel.to_vec(),
            user: Vec::new(),
            addr: None,
        }
    }

    fn comm(tid: i64, at_ms: u64) -> Comm {
        Comm {
            pid: tid,
            tid,
            at_ns: at_ms * MS,
            comm: "shikumi".to_owned(),
        }
    }

    // the build's own process is the shikumi that took its name last before the trace began, not
    // its owner started later; its samples inside the late step are placed in the kernel by their
    // whole kernel chain, to where the thread entered the kernel, or in the program, the other
    // process's are passed over, and the stretch no sample covers is the remainder.
    #[test]
    fn a_late_step_s_samples_say_kernel_or_program_with_the_rest_a_remainder() {
        let symbols = Symbols::of(KALLSYMS).unwrap();
        let build = Traced {
            row: "public-signature-near-reserve".to_owned(),
            ..traced((2 * MS, 100 * MS), vec![late(10, 16)])
        };
        let comms = [comm(7, 1), comm(9, 5)];
        let fault = [
            0xffff_ffff_8100_1010,
            0xffff_ffff_8100_2010,
            0xffff_ffff_8100_3010,
            0xffff_ffff_8100_4010,
            0xffff_ffff_8100_5010,
        ];
        let samples = [
            sample(7, 13, &fault),
            sample(7, 14, &fault),
            sample(9, 14, &fault),
            sample(7, 15, &fault),
            sample(7, 16, &[]),
            sample(7, 30, &[]),
        ];
        let ran = ran_in(&build, &build.late, &comms, &samples, &symbols, MS).unwrap();
        assert_eq!(
            ran,
            [Ran {
                step: "state".to_owned(),
                late_ns: 6 * MS,
                kernel: vec![(
                    "clear_page_erms <- do_anonymous_page <- handle_mm_fault <- exc_page_fault \
                     <- asm_exc_page_fault"
                        .to_owned(),
                    3
                )],
                program: 1,
                covered_ns: 4 * MS,
            }]
        );
        assert_eq!(ran[0].remainder_ns(), 2 * MS);
    }

    // a capture with no shikumi started before the build's trace can't name its workers,
    // and says so rather than reading another process's samples as the build's.
    #[test]
    fn no_shikumi_before_the_trace_is_not_read() {
        let symbols = Symbols::of(KALLSYMS).unwrap();
        let build = traced((2 * MS, 100 * MS), vec![late(10, 16)]);
        let error = ran_in(&build, &build.late, &[comm(9, 5)], &[], &symbols, MS).unwrap_err();
        assert!(error.contains("no shikumi process"), "{error}");
    }

    // a held poll's samples are its worker's over its hold, on the step its task held under: the
    // worker it names, never the build's main thread, and none from outside the hold.
    #[test]
    fn a_held_poll_s_samples_are_its_worker_s_over_its_hold() {
        let symbols = Symbols::of(KALLSYMS).unwrap();
        let span = shikumi_trace::Span::new(
            shikumi_trace::Step::State,
            None,
            0,
            40 * MS,
            vec![shikumi_trace::Release::Start],
        )
        .unwrap()
        .with_task(Some(3));
        let held = shikumi_trace::WaitLine::new(
            shikumi_trace::WaitKind::Held,
            None,
            None,
            (10 * MS, 10 * MS, 20 * MS),
        )
        .unwrap()
        .with_task(Some(3))
        .with_thread(Some(11));
        let build = Traced {
            held: shikumi_trace::held_stretches(&[span], &[], &[held]),
            ..traced((0, 100 * MS), Vec::new())
        };
        let fault = [
            0xffff_ffff_8100_1010,
            0xffff_ffff_8100_2010,
            0xffff_ffff_8100_3010,
        ];
        let samples = [
            sample(11, 12, &fault),
            sample(11, 15, &[]),
            sample(7, 16, &fault),
            sample(11, 30, &[]),
        ];
        let ran = ran_in(&build, &build.held, &[comm(7, 1)], &samples, &symbols, MS).unwrap();
        assert_eq!(
            ran,
            [Ran {
                step: "state".to_owned(),
                late_ns: 10 * MS,
                kernel: vec![(
                    "clear_page_erms <- do_anonymous_page <- handle_mm_fault".to_owned(),
                    1
                )],
                program: 1,
                covered_ns: 2 * MS,
            }]
        );
    }
}
