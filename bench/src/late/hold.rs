//! the Nix daemon over each timed Shikumi build's `hold` step, the one call that asks the daemon
//! to hold the build's store paths: what its processes ran on their CPUs, from a cpu-clock
//! capture, and what they switched off them in, from a switch capture, inside the step, with the
//! rest of the step a remainder.

use std::path::Path;

use shikumi_trace::Step;

use super::owner::DaemonSamples;
use crate::record::Record;

/// one `hold` step of a build, on the monotonic clock its captures use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub build: String,
    pub from_ns: u64,
    pub to_ns: u64,
}

/// each `hold` step in `trace`, a build's, named `build`.
pub fn holds_in(build: &str, trace: crate::traces::Lines<'_>) -> Vec<Hold> {
    let start = trace.started_ns;
    crate::steps::spans(trace.lines)
        .iter()
        .filter(|span| span.step() == Step::Hold)
        .map(|span| Hold {
            build: build.to_owned(),
            from_ns: start + span.start_ns(),
            to_ns: start + span.end_ns(),
        })
        .collect()
}

/// every timed Shikumi build's holds among `records`, from the traces the job kept in `traces`,
/// each trace read on the pool, in `records`' order.
pub fn holds(records: &[Record], traces: &Path) -> Result<Vec<Hold>, String> {
    crate::traces::each_kept(records, traces, |record, kept| {
        Ok(holds_in(&kept.build(record), kept.view()))
    })
}

/// each of `holds`, keyed in `on_cpu` and `switched` by its index: the daemon's time on its CPU,
/// one `period_ns` a sample, and its switches off it, each by kernel stack.
pub fn render_holds(
    holds: &[Hold],
    on_cpu: &DaemonSamples<usize>,
    period_ns: u64,
    switched: &DaemonSamples<usize>,
) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let named = |counts: Option<&std::collections::BTreeMap<String, u64>>| -> (u64, String) {
        let Some(counts) = counts else {
            return (0, "none".to_owned());
        };
        let all = counts.values().sum();
        let each: Vec<String> = super::owner::ranked(counts)
            .into_iter()
            .map(|(stack, count)| format!("{count} {stack}"))
            .collect();
        (all, each.join(", "))
    };
    let mut out = format!(
        "the Nix daemon over each timed build's hold: its processes' samples on their CPUs, one \
         period of {:.3} ms each, and their switches off them, counted, not timed\n\n",
        ms(period_ns)
    );
    for (k, hold) in holds.iter().enumerate() {
        let held_ns = hold.to_ns.saturating_sub(hold.from_ns);
        let (samples, ran) = named(on_cpu.by_window.get(&k));
        let (switches, waited) = named(switched.by_window.get(&k));
        let ran_ns = samples * period_ns;
        // the daemon runs a process per connection, so its samples can stand for more time than
        // the hold, which then leaves no remainder to give.
        let remainder = if ran_ns <= held_ns {
            format!(
                "remainder {:.3} ms, off the daemon's CPU or between its samples",
                ms(held_ns - ran_ns)
            )
        } else {
            "no remainder: the daemon's processes ran longer than the hold between them".to_owned()
        };
        out.push_str(&format!(
            "{}: hold {:.3} ms; the daemon on its CPU {:.3} ms in {samples} samples: {ran}; \
             switched off its CPU {switches} times: {waited}; {remainder}\n",
            hold.build,
            ms(held_ns),
            ms(ran_ns)
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::owner::{IN_THE_PROGRAM, daemon_samples};
    use super::*;

    const MS: u64 = 1_000_000;

    // a build's hold is read from its trace onto the captures' clock, and the daemon's samples
    // inside it, and none outside it or of another process, are what it ran and what it switched
    // out in, with the hold's rest a remainder.
    #[test]
    fn a_build_s_hold_names_what_the_daemon_ran_and_waited_in() {
        use crate::perf_data::tests::{file, mapped, named, round, switch};
        // the build's own task's spans, on worker thread 5.
        let on_its_task = |step, stretch| {
            let span =
                crate::trace_text::span(step, None, stretch, vec![shikumi_trace::Release::Start]);
            shikumi_trace::Line::Span(span.with_task(Some(1)).with_thread(Some(5)))
        };
        let trace = crate::trace_text::trace(
            1000 * MS,
            &[
                on_its_task(shikumi_trace::Step::State, (MS, 5 * MS)),
                on_its_task(shikumi_trace::Step::Hold, (10 * MS, 110 * MS)),
            ],
        );
        let holds = holds_in(
            "no-op c round 0",
            crate::traces::read(&trace).unwrap().view(),
        );
        assert_eq!(
            holds,
            [Hold {
                build: "no-op c round 0".to_owned(),
                from_ns: 1010 * MS,
                to_ns: 1110 * MS,
            }]
        );
        let directory = tempfile::tempdir().unwrap();
        let kallsyms = directory.path().join("kallsyms");
        std::fs::write(
            &kallsyms,
            "0000000000001000 T _text\n0000000000001010 t futex_wait\n\
             0000000000001020 t do_futex\n0000000000001030 t btrfs_sync_file\n",
        )
        .unwrap();
        let cpu = directory.path().join("cpu.data");
        std::fs::write(
            &cpu,
            file(&[
                mapped(0x1000),
                named(5, 0, "nix-daemon"),
                named(7, 0, "shikumi"),
                switch(5, 0, 1020 * MS, &[0x1030]),
                switch(5, 1, 1030 * MS, &[]),
                switch(5, 0, 1040 * MS, &[0x1030]),
                switch(7, 2, 1050 * MS, &[0x1030]),
                round(),
                switch(5, 0, 1200 * MS, &[0x1030]),
                round(),
            ]),
        )
        .unwrap();
        let switches = directory.path().join("switches.data");
        std::fs::write(
            &switches,
            file(&[
                mapped(0x1000),
                named(5, 0, "nix-daemon"),
                switch(5, 0, 1060 * MS, &[0x1010, 0x1020]),
                switch(5, 0, 1070 * MS, &[0x1010, 0x1020]),
                round(),
            ]),
        )
        .unwrap();
        let windows: Vec<(usize, u64, u64)> = holds
            .iter()
            .enumerate()
            .map(|(k, hold)| (k, hold.from_ns, hold.to_ns))
            .collect();
        let on_cpu = daemon_samples(&cpu, &windows, &kallsyms).unwrap();
        let switched = daemon_samples(&switches, &windows, &kallsyms).unwrap();
        let rendered = render_holds(&holds, &on_cpu, MS, &switched);
        let expected = format!(
            "no-op c round 0: hold 100.000 ms; the daemon on its CPU 3.000 ms in 3 samples: 2 \
             btrfs_sync_file, 1 {IN_THE_PROGRAM}; switched off its CPU 2 times: 2 futex_wait <- \
             do_futex; remainder 97.000 ms, off the daemon's CPU or between its samples"
        );
        assert!(rendered.contains(&expected), "{rendered}");
    }
}
