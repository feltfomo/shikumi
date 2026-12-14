//! a program's time inside each system call over each job step, from a system-wide `cpu-clock`
//! capture at a fixed period with kernel chains, and how often it switched out inside each, from a
//! `context-switches` capture with kernel chains where one's given.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use super::*;
use crate::perf_data::{Comm, Sample, Symbols};

/// what a program did inside one system call over a step.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Inside {
    /// its samples there, each standing for the capture's period, in nanoseconds.
    pub on_cpu_ns: u64,
    /// how many times one of its threads switched out there.
    pub switched: u64,
}

/// a program's system calls over one job step, by the call's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepSyscalls {
    pub name: String,
    pub depth: usize,
    pub wall_ns: u64,
    pub calls: BTreeMap<String, Inside>,
}

/// the system call a kernel chain, innermost frame first as perf records it, was inside: its
/// outermost frame named for a call's entry, `__x64_sys_<name>`, `__se_sys_<name>` or
/// `__do_sys_<name>`, with an LLVM suffix such as `.llvm.16336979630226103839` dropped. Linux
/// 7.3.1 names unlink, rename and linkat's entries `__se_sys_*` and openat's `__x64_sys_openat`,
/// as `perf script` showed them on a real capture.
pub fn call_of<'a>(frames: impl DoubleEndedIterator<Item = &'a str>) -> Option<&'a str> {
    frames.rev().find_map(|frame| {
        let name = ["__x64_sys_", "__se_sys_", "__do_sys_"]
            .iter()
            .find_map(|prefix| frame.strip_prefix(prefix))?;
        Some(name.split_once(".llvm.").map_or(name, |(name, _)| name))
    })
}

/// the most bytes of a process's name its COMM records carry.
const COMM_BYTES: usize = 15;

/// the processes named `program` by their main thread's COMM records.
fn programs(comms: &[Comm], program: &str) -> HashSet<i64> {
    comms
        .iter()
        .filter(|comm| comm.pid == comm.tid && comm.comm == program)
        .map(|comm| comm.pid)
        .collect()
}

/// `samples` of `program`'s processes inside each of `steps`, put on their calls in `calls`, one
/// map a step: each counts `each` into what [`Inside`] it adds to, a call's name kept once, as
/// the first sample in it finds it. a sample in no call is passed over.
fn tally(
    (steps, calls): (&[JobStep], &mut [BTreeMap<String, Inside>]),
    (samples, comms): (&[Sample], &[Comm]),
    symbols: &Symbols,
    program: &str,
    each: impl Fn(&mut Inside),
) {
    let pids = programs(comms, program);
    for (step, calls) in steps.iter().zip(calls) {
        let inside =
            crate::perf_data::within(samples, |sample| sample.at_ns, (step.from_ns, step.to_ns));
        for sample in inside.iter().filter(|sample| pids.contains(&sample.pid)) {
            let frames = sample.kernel.iter().map(|ip| symbols.named(*ip));
            let Some(call) = call_of(frames) else {
                continue;
            };
            match calls.get_mut(call) {
                Some(counted) => each(counted),
                None => each(calls.entry(call.to_owned()).or_default()),
            }
        }
    }
}

/// each of `steps` with `program`'s system calls, from the `cpu-clock` capture `cpu` and, where
/// given, the `context-switches` capture `switches`, their kernel frames named by `kallsyms`,
/// this boot's symbols.
pub fn syscalls(
    steps: &[JobStep],
    cpu: &Path,
    switches: Option<&Path>,
    kallsyms: &Path,
    program: &str,
) -> Result<Vec<StepSyscalls>, String> {
    // a process's COMM is its name cut to the kernel's limit (15 bytes on Linux 7.3.7, as a
    // `PR_SET_NAME` of 26 bytes read back from /proc/self/comm showed), so a longer name would
    // match nothing and the reading would say nothing of why.
    if program.len() > COMM_BYTES {
        return Err(format!(
            "{program:?} is {} bytes, past the {COMM_BYTES} the kernel keeps of a process's name, \
             so no process would match it: give its first {COMM_BYTES} bytes",
            program.len()
        ));
    }
    let windows: Vec<(u64, u64)> = steps
        .iter()
        .map(|step| (step.from_ns, step.to_ns))
        .collect();
    let symbols = Symbols::read(kallsyms)?;
    let read = |path: &Path| -> Result<crate::perf_data::Read, String> {
        crate::perf_data::check_clock(path)?;
        let (read, _) = crate::perf_data::read(path, &windows)?;
        symbols.check(read.kernel_text)?;
        Ok(read)
    };
    let period_ns = crate::perf_data::sample_period(cpu)?;
    let on_cpu = read(cpu)?;
    let mut calls: Vec<BTreeMap<String, Inside>> = vec![BTreeMap::new(); steps.len()];
    tally(
        (steps, &mut calls),
        (&on_cpu.samples, &on_cpu.comms),
        &symbols,
        program,
        |inside| inside.on_cpu_ns += period_ns,
    );
    if let Some(switches) = switches {
        let switched = read(switches)?;
        tally(
            (steps, &mut calls),
            (&switched.samples, &switched.comms),
            &symbols,
            program,
            |inside| inside.switched += 1,
        );
    }
    Ok(steps
        .iter()
        .zip(calls)
        .map(|(step, calls)| StepSyscalls {
            name: step.name.clone(),
            depth: step.depth,
            wall_ns: step.wall_ns(),
            calls,
        })
        .collect())
}

/// `steps` as a table: per step, each call the program was inside, its time on a CPU there in
/// milliseconds and how often it switched out there, most time first; a step with none is left
/// out.
pub fn render_syscalls(program: &str, steps: &[StepSyscalls]) -> String {
    let mut out = format!(
        "\n{program}'s system calls by job step, from the captures: its time on a CPU inside each, \
         in ms, and how often it switched out inside each:\n"
    );
    for step in steps.iter().filter(|step| !step.calls.is_empty()) {
        writeln!(
            out,
            "{}{} ({:.2} s)",
            "  ".repeat(step.depth),
            step.name,
            step.wall_ns as f64 / 1e9
        )
        .unwrap();
        let mut calls: Vec<(&String, &Inside)> = step.calls.iter().collect();
        calls.sort_by(|a, b| b.1.on_cpu_ns.cmp(&a.1.on_cpu_ns).then(a.0.cmp(b.0)));
        for (call, inside) in calls {
            writeln!(
                out,
                "{}  {:>10.3} ms {:>8} switched  {call}",
                "  ".repeat(step.depth),
                inside.on_cpu_ns as f64 / 1e6,
                inside.switched
            )
            .unwrap();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // a program name past what the kernel keeps of one is refused before any capture is read,
    // naming the limit; one at the limit goes on to read.
    #[test]
    fn a_program_name_past_the_kernel_s_limit_is_refused() {
        let missing = Path::new("/nonexistent/capture");
        let refused = syscalls(&[], missing, None, missing, "rustc-long-name1").unwrap_err();
        assert!(
            refused.contains("past the 15 the kernel keeps"),
            "{refused}"
        );
        let at_limit = syscalls(&[], missing, None, missing, "rustc-long-name").unwrap_err();
        assert!(!at_limit.contains("past the"), "{at_limit}");
    }

    // the frames as `perf script` named them on a real capture of creates, links, renames and
    // unlinks under Linux 7.3.1: the outermost entry frame names the call, with its LLVM
    // suffix dropped, whatever lies under it; a chain with no entry frame is in none.
    #[test]
    fn a_chain_is_put_on_its_outermost_entry_frame() {
        let inner_first = |frames: &[&'static str]| call_of(frames.iter().copied());
        assert_eq!(
            inner_first(&[
                "__btrfs_unlink_inode",
                "btrfs_unlink",
                "vfs_unlink",
                "filename_unlinkat",
                "__se_sys_unlink.llvm.16336979630226103839",
                "do_syscall_64",
            ]),
            Some("unlink")
        );
        assert_eq!(
            inner_first(&[
                "btrfs_link",
                "vfs_link",
                "filename_linkat",
                "__se_sys_linkat"
            ]),
            Some("linkat")
        );
        assert_eq!(
            inner_first(&[
                "path_openat",
                "do_file_open",
                "do_sys_openat2",
                "__x64_sys_openat"
            ]),
            Some("openat")
        );
        assert_eq!(
            inner_first(&["clear_page_erms", "asm_exc_page_fault"]),
            None
        );
    }

    // a step's calls hold only its program's samples inside it, each put on its call; another
    // program's, and its own outside the step or in no call, are passed over. the samples are
    // planted as a `cpu-clock` capture with kernel chains records them (`perf evlist -v` of the
    // real capture: sample_type IP|TID|TIME|CALLCHAIN|CPU|IDENTIFIER, exclude_callchain_user).
    #[test]
    fn a_step_s_calls_are_its_program_s_samples_inside_it() {
        let symbols = Symbols::of(
            "ffffffff81000000 T _text\n\
             ffffffff81001000 T __se_sys_linkat\n\
             ffffffff81002000 T filename_linkat\n\
             ffffffff81003000 T __x64_sys_openat\n\
             ffffffff81004000 T path_openat\n\
             ffffffff81005000 T clear_page_erms\n",
        )
        .unwrap();
        let (link, open, page) = (
            vec![0xffff_ffff_8100_2010, 0xffff_ffff_8100_1010],
            vec![0xffff_ffff_8100_4010, 0xffff_ffff_8100_3010],
            vec![0xffff_ffff_8100_5010],
        );
        let sample = |pid: i64, at_ns: u64, kernel: &Vec<u64>| Sample {
            pid,
            tid: pid,
            cpu: 0,
            at_ns,
            kernel: kernel.clone(),
            user: Vec::new(),
            addr: None,
        };
        let comm = |pid: i64, comm: &str| Comm {
            pid,
            tid: pid,
            at_ns: 0,
            comm: comm.to_owned(),
        };
        let samples = [
            sample(7, 5, &link),
            sample(7, 15, &link),
            sample(7, 16, &open),
            sample(7, 17, &page),
            sample(8, 18, &link),
            sample(7, 40, &open),
        ];
        let comms = [comm(7, "rustc"), comm(8, "cargo")];
        let step = JobStep {
            name: "round 0 build edit-after-cold c: timed build".to_owned(),
            from_ns: 10,
            to_ns: 30,
            ended: true,
            depth: 0,
            command_ns: 0.0,
            machine_ns: 0.0,
            writeback: None,
            cgroup: None,
        };
        let mut counted = [BTreeMap::new()];
        tally(
            (std::slice::from_ref(&step), &mut counted),
            (&samples, &comms),
            &symbols,
            "rustc",
            |inside| inside.on_cpu_ns += 100_000,
        );
        let [calls] = &counted;
        let on = |on_cpu_ns| Inside {
            on_cpu_ns,
            switched: 0,
        };
        assert_eq!(
            calls,
            &BTreeMap::from([
                ("linkat".to_owned(), on(100_000)),
                ("openat".to_owned(), on(100_000))
            ])
        );
    }
}
