//! the breakdown as the table `bar late` prints.

use std::collections::BTreeMap;

use shikumi_trace::{Late, Lateness};

use super::Build;
use super::breakdown::{Broken, Part, UNNAMED};
use super::capture::Capture;
use super::cpu::{Cpu, Split, Unsplit};

/// the breakdown as one table, read top to bottom: per row and candidate, then per kind of step,
/// each group's steps past the bound and their lateness, every part with its share, and the
/// remainder and the unnamed blocking-pool parks each on its own line, then the same lateness
/// split by the runtime thread's scheduler counters, with the steps they don't split by why; then
/// the build slots over each build's critical-path waits for admission; then every step past the
/// bound with its parts, marked where it isn't late once its wait for a CPU is taken off.
pub fn render(builds: &[Build], capture: Option<&Capture>) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let mut out = String::new();
    if let Some(capture) = capture {
        match &capture.switches {
            Ok(switches) => out.push_str(&format!(
                "the system-wide capture, read within {} stretches after {} reads past the late \
                 steps' windows: {} switches kept\n",
                capture.decoded.len(),
                capture.timing.widenings,
                switches.len()
            )),
            Err(why) => out.push_str(&format!(
                "the system-wide capture couldn't be read, so it's not observed: {why}\n"
            )),
        }
        if let Some(system) = &capture.system {
            let losses = &system.read.losses;
            let placed: u64 = losses.places().iter().map(|loss| loss.lost).sum();
            out.push_str(&format!(
                "the system-wide capture lost {placed} records in {} places, and perf counted {} \
                 lost as it ended: no stretch is drawn over a place\n",
                losses.places().len(),
                losses.counted()
            ));
        }
        out.push_str(&format!(
            "the runtime threads' stack captures: {} threads read\n",
            capture.stacks.kept.len()
        ));
        out.push_str(&format!(
            "the runtime threads' cpu-clock captures: {} threads read\n",
            capture.ran.kept.len()
        ));
        out.push_str(&format!(
            "the heavy builds' per-process captures: {} processes read\n",
            capture.threads.kept.seen.len()
        ));
        match &capture.wakes {
            None => {}
            Some(Ok(wakes)) => out.push_str(&format!(
                "the wakeup capture: {} wakeups read within the same stretches\n",
                wakes.count()
            )),
            Some(Err(why)) => out.push_str(&format!(
                "the wakeup capture couldn't be read, so no wait is named by its waker: {why}\n"
            )),
        }
        for (file, why) in &capture.threads.unread {
            out.push_str(&format!(
                "a per-process capture perf couldn't read, so its waits name no contenders: {}: \
                 {why}\n",
                file.display()
            ));
        }
        for (file, why) in &capture.ran.unread {
            out.push_str(&format!(
                "a cpu-clock capture perf couldn't read, so its thread's running isn't named by \
                 what ran: {}: {why}\n",
                file.display()
            ));
        }
        let mut dumps: BTreeMap<Option<u32>, usize> = BTreeMap::new();
        for (file, dump) in &capture.stack_dumps {
            match dump {
                Ok(bytes) => *dumps.entry(*bytes).or_default() += 1,
                Err(why) => out.push_str(&format!(
                    "a stack capture whose user-stack copy couldn't be read: {}: {why}\n",
                    file.display()
                )),
            }
        }
        for (bytes, files) in dumps {
            match bytes {
                Some(bytes) => out.push_str(&format!(
                    "{files} stack captures copy {bytes} bytes of the user stack a sample, so a \
                     stack is unwound no further than that copy reaches\n"
                )),
                None => out.push_str(&format!("{files} stack captures copy no user stack\n")),
            }
        }
        for (file, why) in &capture.stacks.unread {
            out.push_str(&format!(
                "a stack capture perf couldn't read, not observed: {}: {why}\n",
                file.display()
            ));
        }
        out.push('\n');
    }
    let steps: usize = builds.iter().map(|build| build.steps.len()).sum();
    let late: u64 = builds
        .iter()
        .flat_map(|b| &b.steps)
        .map(Broken::lateness_ns)
        .sum();
    let counted = builds
        .iter()
        .flat_map(|b| &b.steps)
        .filter(|step| step.late.is_late())
        .count();
    out.push_str(&format!(
        "{steps} steps past the bound in {} Shikumi builds, {:.3} ms past their reasons in all; \
         {counted} of them late once each one's wait for a CPU is taken off\n\n",
        builds.len(),
        ms(late)
    ));
    out.push_str(
        "| group | late steps | late ms | part | ms | share of the group's lateness | cpu-clock \
         samples |\n",
    );
    out.push_str("| --- | --- | --- | --- | --- | --- | --- |\n");
    let mut groups: BTreeMap<String, Vec<&Broken>> = BTreeMap::new();
    for build in builds {
        for step in &build.steps {
            groups
                .entry(format!("{} {}", build.row, build.candidate))
                .or_default()
                .push(step);
        }
    }
    let mut kinds: BTreeMap<String, Vec<&Broken>> = BTreeMap::new();
    for step in builds.iter().flat_map(|b| &b.steps) {
        kinds.entry(kind(&step.late)).or_default().push(step);
    }
    for (name, steps) in groups.iter().chain(kinds.iter()) {
        let total: u64 = steps.iter().map(|s| s.lateness_ns()).sum();
        let mut parts: BTreeMap<&Part, u64> = BTreeMap::new();
        let mut samples: BTreeMap<&Part, u64> = BTreeMap::new();
        let mut remainder = 0;
        let mut unnamed = 0;
        for step in steps {
            for (part, ns) in &step.parts {
                *parts.entry(part).or_default() += ns;
            }
            for (part, count) in &step.samples {
                *samples.entry(part).or_default() += count;
            }
            remainder += step.remainder_ns;
            unnamed += step.unnamed_ns;
        }
        let share = |ns: u64| match total {
            0 => 0.0,
            total => 100.0 * ns as f64 / total as f64,
        };
        let mut ordered: Vec<(&Part, u64)> = parts.into_iter().collect();
        ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        for (part, ns) in ordered {
            let sampled = samples
                .get(part)
                .map_or_else(|| "-".to_owned(), u64::to_string);
            out.push_str(&format!(
                "| {name} | {} | {:.3} | {part} | {:.3} | {:.1}% | {sampled} |\n",
                steps.len(),
                ms(total),
                ms(ns),
                share(ns)
            ));
        }
        out.push_str(&format!(
            "| {name} | {} | {:.3} | remainder: lateness no record covers | {:.3} | {:.1}% | - |\n",
            steps.len(),
            ms(total),
            ms(remainder),
            share(remainder)
        ));
        out.push_str(&format!(
            "| {name} | {} | {:.3} | remainder: {UNNAMED} | {:.3} | {:.1}% | - |\n",
            steps.len(),
            ms(total),
            ms(unnamed),
            share(unnamed)
        ));
        let mut split = Split::default();
        let mut unsplit: BTreeMap<Unsplit, u64> = BTreeMap::new();
        for step in steps {
            match step.cpu {
                Cpu::Split(each) => {
                    split.on_cpu_ns += each.on_cpu_ns;
                    split.waiting_ns += each.waiting_ns;
                    split.parked_ns += each.parked_ns;
                    split.over_ns += each.over_ns;
                }
                Cpu::NotRecorded(why) => *unsplit.entry(why).or_default() += step.lateness_ns(),
            }
        }
        let scheduler = [
            (ON_CPU.to_owned(), split.on_cpu_ns),
            (WAITING.to_owned(), split.waiting_ns),
            (PARKED.to_owned(), split.parked_ns),
            (format!("remainder: {OVER}"), split.over_ns),
        ];
        let unsplit = unsplit
            .into_iter()
            .map(|(why, ns)| (format!("not split: {why}"), ns));
        for (part, ns) in scheduler.into_iter().chain(unsplit) {
            out.push_str(&format!(
                "| {name} | {} | {:.3} | scheduler: {part} | {:.3} | {:.1}% | - |\n",
                steps.len(),
                ms(total),
                ms(ns),
                share(ns)
            ));
        }
    }
    out.push_str(&admission(builds));
    out.push_str("\nevery late step, by row, candidate and round:\n\n");
    for build in builds {
        for step in &build.steps {
            let parts: Vec<String> = step
                .parts
                .iter()
                .map(|(part, ns)| match step.samples.get(part) {
                    Some(count) => format!("{part} {:.3} ms, {count} samples", ms(*ns)),
                    None => format!("{part} {:.3} ms", ms(*ns)),
                })
                .collect();
            out.push_str(&format!(
                "- {} {} round {}: {} {:.3} ms late: {}; remainder {:.3} ms",
                build.row,
                build.candidate,
                build.round,
                step.late,
                ms(step.lateness_ns()),
                parts.join("; "),
                ms(step.remainder_ns)
            ));
            if step.unnamed_ns > 0 {
                out.push_str(&format!(
                    "; remainder {UNNAMED} {:.3} ms",
                    ms(step.unnamed_ns)
                ));
            }
            if !step.late.is_late() {
                out.push_str("; not late once its wait for a CPU is taken off");
            }
            match step.cpu {
                Cpu::Split(split) => out.push_str(&format!(
                    "; scheduler: {ON_CPU} {:.3} ms, {WAITING} {:.3} ms, {PARKED} {:.3} ms, \
                     remainder {OVER} {:.3} ms",
                    ms(split.on_cpu_ns),
                    ms(split.waiting_ns),
                    ms(split.parked_ns),
                    ms(split.over_ns)
                )),
                Cpu::NotRecorded(why) => out.push_str(&format!("; scheduler: not split: {why}")),
            }
            out.push('\n');
            if !step.contenders.is_empty() {
                let named: Vec<String> = step
                    .contenders
                    .iter()
                    .map(|(what, n)| format!("{what} ({n} samples)"))
                    .collect();
                out.push_str(&format!(
                    "  its futex waits' contenders, other threads in the allocator meanwhile: {}\n",
                    named.join("; ")
                ));
            }
        }
    }
    out
}

/// how the scheduler split's parts are named wherever the breakdown prints them.
const ON_CPU: &str = "on its CPU";
const WAITING: &str = "waiting for a CPU";
const PARKED: &str = "parked, off its CPU and not waiting for one";
const OVER: &str = "the counters' growth past the lateness";

/// each build's critical-path waits for admission with the build slots over them, by row,
/// candidate and round, each build's sum and then each wait of a millisecond or more: whether a
/// slot sat free while the path's unit, its data there, waited to be admitted.
fn admission(builds: &[Build]) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let mut out = String::from(
        "\nbuild slots over each wait for admission on a build's critical path, its slots the \
         most its units held at once, then each wait of 1 ms or longer:\n\n| build | slots | waits | \
         waited ms | a slot free ms | longest free ms | free slot-ms | fewest held |\n| --- | \
         --- | --- | --- | --- | --- | --- | --- |\n",
    );
    let mut each = String::new();
    for build in builds
        .iter()
        .filter(|build| !build.admission.waits.is_empty())
    {
        let waits = &build.admission.waits;
        let name = format!("{} {} round {}", build.row, build.candidate, build.round);
        out.push_str(&format!(
            "| {name} | {} | {} | {:.3} | {:.3} | {:.3} | {:.3} | {} |\n",
            build.admission.slots,
            waits.len(),
            ms(waits.iter().map(|w| w.to_ns - w.from_ns).sum()),
            ms(waits.iter().map(|w| w.free_ns).sum()),
            ms(waits.iter().map(|w| w.longest_free_ns).max().unwrap_or(0)),
            ms(waits.iter().map(|w| w.free_slot_ns).sum()),
            waits.iter().map(|w| w.fewest_held).min().unwrap_or(0),
        ));
        for wait in waits.iter().filter(|w| w.to_ns - w.from_ns >= 1_000_000) {
            each.push_str(&format!(
                "- {name}: {} waited {:.3} ms from {:.3} ms, a slot free {:.3} ms, the longest \
                 {:.3} ms, {:.3} free slot-ms, fewest held {}\n",
                wait.unit.as_deref().unwrap_or("the build's own step"),
                ms(wait.to_ns - wait.from_ns),
                ms(wait.from_ns),
                ms(wait.free_ns),
                ms(wait.longest_free_ns),
                ms(wait.free_slot_ns),
                wait.fewest_held
            ));
        }
    }
    out.push('\n');
    out.push_str(&each);
    out
}

/// a late step's kind as the table groups it: the step, the build's own or a unit's, and whether
/// it started late or asked late.
fn kind(late: &Late) -> String {
    let whose = if late.unit.is_some() {
        "a unit's"
    } else {
        "the build's"
    };
    let what = match late.what {
        Lateness::Started => "started",
        Lateness::Asked => "asked",
    };
    format!("{} ({whose}, {what} late)", late.step.as_str())
}
