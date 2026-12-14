//! `bar step-parts`: each timed Shikumi build's spans of one step of the build's own, each run from
//! its start to its end placed on what the build's trace says it waited on meanwhile, as `bar late`
//! places a late step's stretch, beside whether the build held anything in the store.

use std::path::Path;

use shikumi_trace::{Line, Step};

use crate::record::Record;

/// one span of the step, in its trace's time, with its run's parts in nanoseconds, the most first
/// and the unaccounted time last; they add up to the span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRun {
    pub build: String,
    pub from_ns: u64,
    pub to_ns: u64,
    pub parts: Vec<(String, u64)>,
    /// whether the build ran a hold of its own, which it does only once a guard missed.
    pub held: bool,
}

/// every span of `step` of the build's own in `lines`, a build's trace named `build`.
pub fn of(build: &str, lines: &[Line], step: Step) -> Vec<StepRun> {
    let spans = crate::steps::spans(lines);
    let waits: Vec<_> = lines.iter().filter_map(Line::wait).cloned().collect();
    let held = spans
        .iter()
        .any(|span| span.step() == Step::Hold && span.unit().is_none());
    shikumi_trace::place_runs(&spans, &waits, |span| {
        span.step() == step && span.unit().is_none()
    })
    .into_iter()
    .map(|(index, parts)| StepRun {
        build: build.to_owned(),
        from_ns: spans[index].start_ns(),
        to_ns: spans[index].end_ns(),
        parts: parts
            .into_iter()
            .map(|(cause, ns)| (cause.to_string(), ns))
            .collect(),
        held,
    })
    .collect()
}

/// every timed Shikumi build's spans of `step` in `records`, from the traces the job kept in
/// `traces`, each trace read on the pool, in `records`' order.
pub fn read_job(records: &[Record], traces: &Path, step: Step) -> Result<Vec<StepRun>, String> {
    crate::traces::each_kept(records, traces, |record, kept| {
        Ok(of(&kept.build(record), &kept.lines, step))
    })
}

/// each span with its parts, one line a span and one a part.
pub fn render(runs: &[StepRun], step: Step) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let mut out = String::new();
    for run in runs {
        out.push_str(&format!(
            "{}, {}: {:.3} ms, from {:.3} to {:.3} ms; {}\n",
            run.build,
            step.as_str(),
            ms(run.to_ns - run.from_ns),
            ms(run.from_ns),
            ms(run.to_ns),
            if run.held {
                "the build held paths in the store"
            } else {
                "the build held nothing"
            }
        ));
        for (part, ns) in &run.parts {
            out.push_str(&format!("  {:>10.3} ms  {part}\n", ms(*ns)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use shikumi_trace::{Release, Span, WaitKind, WaitLine};

    use super::*;

    const MS: u64 = 1_000_000;

    // a guard-held build's state step from 10 to 50 ms, its job running from 10 to 45 and taking
    // the worktree's roots lock from 15 to 35: the run comes back as the lock's 20 ms, the job's
    // 15 around it and 5 unaccounted, and the build held nothing.
    #[test]
    fn a_build_s_state_step_comes_back_by_what_it_waited_on() {
        let site = || {
            Some(shikumi_trace::WakeSite {
                file: "crates/engine/src/schedule.rs".into(),
                line: std::num::NonZeroU32::new(320).unwrap(),
            })
        };
        let wait = |kind, what: Option<&str>, times| {
            Line::Wait(
                WaitLine::new(
                    kind,
                    site(),
                    what.map(|what| shikumi_contract::Text::new(what).unwrap()),
                    times,
                )
                .unwrap()
                .with_task(Some(1)),
            )
        };
        let lines = [
            Line::Span(Span::new(Step::Planning, None, 0, 10 * MS, vec![Release::Start]).unwrap()),
            Line::Span(
                Span::new(
                    Step::State,
                    None,
                    10 * MS,
                    50 * MS,
                    serde_json::from_value(serde_json::json!([{"kind": "after", "span": 0}]))
                        .unwrap(),
                )
                .unwrap()
                .with_task(Some(1)),
            ),
            wait(WaitKind::Job, None, (10 * MS, 10 * MS, 45 * MS)),
            wait(
                WaitKind::Lock,
                Some("/worktree/roots.lock"),
                (15 * MS, 15 * MS, 35 * MS),
            ),
        ];
        let runs = of("round 0 no-op-after-cold c", &lines, Step::State);
        let site = "crates/engine/src/schedule.rs:320";
        assert_eq!(
            runs,
            [StepRun {
                build: "round 0 no-op-after-cold c".to_owned(),
                from_ns: 10 * MS,
                to_ns: 50 * MS,
                parts: vec![
                    (format!("lock: /worktree/roots.lock, from {site}"), 20 * MS),
                    (format!("job: running, from {site}"), 15 * MS),
                    ("unaccounted".to_owned(), 5 * MS),
                ],
                held: false,
            }]
        );
        assert!(
            render(&runs, Step::State).contains("20.000 ms  lock: /worktree/roots.lock"),
            "{}",
            render(&runs, Step::State)
        );
    }

    // a lock take a build's trace records through its hook, in a state step of the same task,
    // comes back as a part naming the line that took it.
    #[test]
    fn a_lock_wait_s_part_names_where_it_was_taken() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let trace = shikumi_trace::Trace::start();
        let taken_at = runtime.block_on(trace.watched(async {
            let start = trace.now();
            let (on_wait, taken_at) = (trace.waits().on_wait(), line!());
            // taken on the blocking pool, as a build takes its locks, so the wait isn't a poll
            // that held its worker.
            let holding = shikumi_parallel::blocking(move || {
                let asked = on_wait(std::path::Path::new("/worktree/roots.lock"));
                std::thread::sleep(std::time::Duration::from_millis(2));
                asked()
            })
            .await;
            drop(holding);
            trace.step(
                &mut shikumi_trace::Chain::of(vec![Release::Start]),
                Step::State,
                None,
                start,
                trace.now(),
            );
            taken_at
        }));
        let mut bytes = Vec::new();
        trace.finish().unwrap().write(&mut bytes).unwrap();
        let lines = crate::traces::read(std::str::from_utf8(&bytes).unwrap())
            .unwrap()
            .lines;
        let rendered = render(
            &of("round 0 no-op-after-cold c", &lines, Step::State),
            Step::State,
        );
        assert!(
            rendered.contains(&format!(
                "lock: /worktree/roots.lock, from {}:{taken_at}",
                file!()
            )),
            "{rendered}"
        );
    }
}
