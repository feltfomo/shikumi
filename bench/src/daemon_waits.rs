//! `bar daemon-waits`: each timed Shikumi build's connect and hold steps split along the daemon
//! connections its trace says opened in them, each connection's own socket and greeting, with the
//! process that served the last of them and the worker that started the step beside the parts.

use std::path::Path;

use shikumi_trace::{DaemonConnection, Line, SchedClass, Step, UnreadRead};

use crate::record::Record;

/// one connect or hold step, in its trace's time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waited {
    pub build: String,
    pub step: Step,
    pub from_ns: u64,
    pub to_ns: u64,
    /// what the trace says of the build's connections; none in a trace from before it said.
    pub opened: Option<Opened>,
    /// the worker that started the step, over it: its time on a CPU and waiting for one, where
    /// the span's counters are one worker's at both ends.
    pub worker: Option<(u64, u64)>,
}

/// the connections that began opening inside a step, and what the build said of its daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    /// those that greeted their daemon before the step ended, in the order they greeted.
    pub connections: Vec<DaemonConnection>,
    /// those that greeted only after it ended, as the pool's rest opens behind a step, in the
    /// order they greeted.
    pub behind: Vec<DaemonConnection>,
    /// the build's own scheduling class, beside its daemon process's.
    pub class: Option<SchedClass>,
    /// what the build's end had to match connections to processes with: the connections open in
    /// the build's process, its own store's and any other's, the serving processes read whole,
    /// those found that couldn't be, and the daemon's processes in a form the reading doesn't
    /// take.
    pub at_end: (u32, u32, u32, u32),
    /// what each of those that couldn't be read said failed; empty in a trace from before builds
    /// said.
    pub unread: Vec<UnreadRead>,
}

/// a step's wall time, split along the last connection it opened: before that connection began
/// opening, its socket's connect, its greeting, and from its greeting to the step's end; with no
/// connection opened in it, the whole step, on connections already open. what those don't cover
/// is the remainder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Parts {
    pub before_ns: u64,
    pub socket_ns: u64,
    pub greeting_ns: u64,
    pub after_ns: u64,
    pub already_open_ns: u64,
    pub remainder_ns: u64,
}

impl Opened {
    /// the one that greeted its daemon last before the step ended; none where none did.
    pub fn last(&self) -> Option<&DaemonConnection> {
        self.connections.last()
    }
}

impl Waited {
    pub fn parts(&self) -> Option<Parts> {
        let opened = self.opened.as_ref()?;
        let wall = self.to_ns - self.from_ns;
        let parts = match opened.last() {
            None => Parts {
                already_open_ns: wall,
                ..Parts::default()
            },
            Some(last) => Parts {
                before_ns: last.began_ns - self.from_ns,
                socket_ns: last.connected_ns.saturating_sub(last.began_ns),
                greeting_ns: last.greeted_ns.saturating_sub(last.connected_ns),
                after_ns: self.to_ns - last.greeted_ns,
                ..Parts::default()
            },
        };
        let covered = parts.before_ns
            + parts.socket_ns
            + parts.greeting_ns
            + parts.after_ns
            + parts.already_open_ns;
        Some(Parts {
            remainder_ns: wall.saturating_sub(covered),
            ..parts
        })
    }
}

/// each connect and hold step in `lines`, a build's trace named `build`.
pub fn of(build: &str, lines: &[Line]) -> Vec<Waited> {
    let daemon = shikumi_trace::build_line(lines).and_then(|build| build.daemon.as_deref());
    crate::steps::spans(lines)
        .iter()
        .filter(|span| matches!(span.step(), Step::Connect | Step::Hold))
        .map(|span| {
            let (from_ns, to_ns) = (span.start_ns(), span.end_ns());
            let opened = daemon.map(|daemon| {
                let mut began: Vec<DaemonConnection> = daemon
                    .connections
                    .iter()
                    .filter(|connection| {
                        from_ns <= connection.began_ns && connection.began_ns <= to_ns
                    })
                    .cloned()
                    .collect();
                began.sort_by_key(|connection| connection.greeted_ns);
                let (connections, behind) = began
                    .into_iter()
                    .partition(|connection| connection.greeted_ns <= to_ns);
                Opened {
                    connections,
                    behind,
                    class: daemon.class,
                    at_end: (daemon.open, daemon.found, daemon.unread, daemon.other_form),
                    unread: daemon.unread_reads.clone(),
                }
            });
            let worker = span.runtime_thread().and_then(|counters| {
                let (start, end) = (counters.start(), counters.end());
                (start.thread == end.thread).then(|| {
                    (
                        end.on_cpu_ns - start.on_cpu_ns,
                        end.run_delay_ns - start.run_delay_ns,
                    )
                })
            });
            Waited {
                build: build.to_owned(),
                step: span.step(),
                from_ns,
                to_ns,
                opened,
                worker,
            }
        })
        .collect()
}

/// every timed Shikumi build's connect and hold steps among `records`, from the traces the job
/// kept in `traces`, each trace read on the pool, in `records`' order.
pub fn read_job(records: &[Record], traces: &Path) -> Result<Vec<Waited>, String> {
    crate::traces::each_kept(records, traces, |record, kept| {
        Ok(of(&kept.build(record), &kept.lines))
    })
}

/// each step with its parts, one line a part.
pub fn render(waits: &[Waited]) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let class = |class: &SchedClass| format!("policy {}, nice {}", class.policy, class.nice);
    let mut out = String::new();
    for wait in waits {
        out.push_str(&format!(
            "{}, {}: {:.3} ms, from {:.3} to {:.3} ms\n",
            wait.build,
            wait.step.as_str(),
            ms(wait.to_ns - wait.from_ns),
            ms(wait.from_ns),
            ms(wait.to_ns)
        ));
        let (Some(parts), Some(opened)) = (wait.parts(), &wait.opened) else {
            out.push_str("  its trace says nothing of its connections\n");
            continue;
        };
        let mut part = |ns: u64, what: &str| {
            if ns > 0 {
                out.push_str(&format!("  {:>10.3} ms  {what}\n", ms(ns)));
            }
        };
        part(
            parts.already_open_ns,
            "on connections already open: none opened in it",
        );
        part(parts.before_ns, "before its last connection began opening");
        part(parts.socket_ns, "its last connection's socket connecting");
        part(parts.greeting_ns, "its last connection's greeting");
        part(parts.after_ns, "from that greeting to the step's end");
        out.push_str(&format!(
            "  {:>10.3} ms  remainder\n",
            ms(parts.remainder_ns)
        ));
        let own = |connection: &DaemonConnection| {
            format!(
                "began {:.3} ms into the step, its socket {:.3} ms, its greeting {:.3} ms, greeted \
                 at {:.3} ms",
                ms(connection.began_ns - wait.from_ns),
                ms(connection.connected_ns.saturating_sub(connection.began_ns)),
                ms(connection
                    .greeted_ns
                    .saturating_sub(connection.connected_ns)),
                ms(connection.greeted_ns)
            )
        };
        let count = opened.connections.len();
        for (at, connection) in opened.connections.iter().enumerate() {
            let last = if at + 1 == count { ", the last" } else { "" };
            out.push_str(&format!(
                "  connection {} of {count}{last}: {}\n",
                at + 1,
                own(connection)
            ));
        }
        for connection in &opened.behind {
            out.push_str(&format!(
                "  behind it: {}, after the step ended\n",
                own(connection)
            ));
        }
        out.push_str(&format!(
            "  beside: {count} connection(s) opened in it; this build's class: {}\n",
            opened
                .class
                .as_ref()
                .map_or_else(|| "not read".to_owned(), class)
        ));
        let last = opened.last();
        if let Some((last, served)) =
            last.and_then(|last| last.served.as_ref().map(|served| (last, served)))
        {
            out.push_str(&format!(
                "  beside: its process {}, {}, started in the clock tick {:.3} to {:.3} ms into \
                 its greeting; over its life to the build's end, on a CPU {:.3} ms, waiting for \
                 one {:.3} ms\n",
                served.pid,
                class(&served.class),
                ms(served.started.start_ns) - ms(last.connected_ns),
                ms(served.started.end_ns) - ms(last.connected_ns),
                ms(served.on_cpu_ns),
                ms(served.run_delay_ns),
            ));
        } else if last.is_some() {
            let (open, found, unread, other_form) = opened.at_end;
            out.push_str(&format!(
                "  beside: no process here was told apart as its connection's: at the build's end \
                 {open} connection(s) open in its process, {found} serving process(es) read whole \
                 and {unread} found unread, {other_form} daemon process(es) in a form not read\n"
            ));
            for process in &opened.unread {
                out.push_str(&format!(
                    "    unread: process {}, its {} read failed: {}\n",
                    process.pid,
                    process.read.as_str(),
                    process.error
                ));
            }
        }
        if let Some((on_cpu_ns, run_delay_ns)) = wait.worker {
            let wall = wait.to_ns - wait.from_ns;
            out.push_str(&format!(
                "  beside: the worker that started it, on a CPU {:.3} ms, waiting for one {:.3} \
                 ms, off a CPU otherwise {:.3} ms\n",
                ms(on_cpu_ns),
                ms(run_delay_ns),
                ms(wall.saturating_sub(on_cpu_ns + run_delay_ns))
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use shikumi_trace::{BuildLine, Daemon, Interval, Release, ServingProcess, Span, Step};

    use super::*;

    const MS: u64 = 1_000_000;

    fn build_line(daemon: Option<Daemon>) -> Line {
        Line::Build(BuildLine {
            daemon: daemon.map(Box::new),
            ..BuildLine::default()
        })
    }

    fn span(step: Step, from: u64, to: u64) -> Line {
        Line::Span(Span::new(step, None, from * MS, to * MS, vec![Release::Start]).unwrap())
    }

    fn connection(began: u64, connected: u64, greeted: u64) -> DaemonConnection {
        DaemonConnection {
            began_ns: began * MS,
            connected_ns: connected * MS,
            greeted_ns: greeted * MS,
            served: None,
        }
    }

    // a hold from 100 to 300 ms opens two connections: one greeted at 150 ms, and the last, which
    // began at 120 ms, connected its socket by 125 ms and was greeted at 180 ms. its parts are 20
    // ms before that connection, 5 ms of socket, 55 ms of greeting and 120 ms after, adding up to
    // the hold. a connection that began in the hold and greeted after it ended, as the pool's fill
    // does, isn't counted as the hold's but kept behind it. a connect with none opened in it is on
    // connections already open,
    // and a trace from before builds said gives no parts.
    #[test]
    fn a_hold_is_split_along_the_last_connection_it_opened() {
        let class = SchedClass {
            policy: 5,
            nice: 16,
        };
        let mut last = connection(120, 125, 180);
        last.served = Some(ServingProcess {
            pid: 900,
            started: Interval {
                start_ns: 130 * MS,
                end_ns: 140 * MS,
            },
            on_cpu_ns: 20 * MS,
            run_delay_ns: 3 * MS,
            class,
        });
        let lines = [
            span(Step::Connect, 10, 40),
            span(Step::Hold, 100, 300),
            build_line(Some(Daemon {
                class: Some(SchedClass { policy: 0, nice: 0 }),
                connections: vec![
                    connection(110, 112, 150),
                    last.clone(),
                    connection(290, 291, 320),
                ],
                open: 3,
                found: 3,
                other_form: 0,
                unread: 0,
                unread_reads: Vec::new(),
            })),
        ];
        let waits = of("round 0 no-op-after-cold c", &lines);
        assert_eq!(waits.len(), 2);
        assert_eq!(
            waits[0].parts(),
            Some(Parts {
                already_open_ns: 30 * MS,
                ..Parts::default()
            })
        );
        assert_eq!(
            waits[1].parts(),
            Some(Parts {
                before_ns: 20 * MS,
                socket_ns: 5 * MS,
                greeting_ns: 55 * MS,
                after_ns: 120 * MS,
                already_open_ns: 0,
                remainder_ns: 0,
            })
        );
        let opened = waits[1].opened.as_ref().unwrap();
        assert_eq!(opened.connections.len(), 2);
        assert_eq!(opened.last(), Some(&last));
        assert_eq!(opened.behind, [connection(290, 291, 320)]);
        let rendered = render(&waits);
        assert!(
            rendered.contains("55.000 ms  its last connection's greeting"),
            "{rendered}"
        );
        assert!(
            rendered.contains("its process 900, policy 5, nice 16, started in the clock tick 5.000 to 15.000 ms into its greeting"),
            "{rendered}"
        );
        let old = of("old", &[span(Step::Hold, 100, 300), build_line(None)]);
        assert_eq!(old[0].parts(), None);
        assert!(render(&old).contains("says nothing of its connections"));
    }

    // each connection a hold opened prints its own socket and greeting, in the order they greeted,
    // the last named; one that began in the hold and greeted only after it ended, as the pool's
    // rest opening behind it does, prints its own line as behind it, and isn't counted among the
    // hold's.
    #[test]
    fn each_connection_a_step_opened_prints_its_own_greeting() {
        let lines = [
            span(Step::Hold, 100, 300),
            build_line(Some(Daemon {
                class: None,
                connections: vec![
                    connection(120, 125, 180),
                    connection(110, 112, 150),
                    connection(150, 151, 320),
                ],
                open: 3,
                found: 0,
                other_form: 0,
                unread: 0,
                unread_reads: Vec::new(),
            })),
        ];
        let rendered = render(&of("round 0 no-op-after-cold c", &lines));
        for line in [
            "  connection 1 of 2: began 10.000 ms into the step, its socket 2.000 ms, its greeting \
             38.000 ms, greeted at 150.000 ms\n",
            "  connection 2 of 2, the last: began 20.000 ms into the step, its socket 5.000 ms, its \
             greeting 55.000 ms, greeted at 180.000 ms\n",
            "  behind it: began 50.000 ms into the step, its socket 1.000 ms, its greeting 169.000 \
             ms, greeted at 320.000 ms, after the step ended\n",
            "  beside: 2 connection(s) opened in it",
        ] {
            assert!(rendered.contains(line), "no {line:?} in:\n{rendered}");
        }
    }

    // a connect whose last connection no process was given says what the build's end had to
    // match with: here 18 connections open against 17 processes read whole and 1 that couldn't
    // be, so a reader sees which side differed, and which read failed for the one unread.
    #[test]
    fn a_connection_given_no_process_says_what_the_match_had() {
        let lines = [
            span(Step::Connect, 10, 40),
            build_line(Some(Daemon {
                class: None,
                connections: vec![connection(12, 13, 30)],
                open: 18,
                found: 17,
                other_form: 0,
                unread: 1,
                unread_reads: vec![UnreadRead {
                    pid: 901,
                    read: shikumi_contract::ProcRead::Schedstat,
                    error: shikumi_contract::Text::new("No such file or directory (os error 2)")
                        .unwrap(),
                }],
            })),
        ];
        let rendered = render(&of("round 0 cold c", &lines));
        assert!(
            rendered.contains(
                "no process here was told apart as its connection's: at the build's end 18 \
                 connection(s) open in its process, 17 serving process(es) read whole and 1 found \
                 unread, 0 daemon process(es) in a form not read\n    \
                 unread: process 901, its schedstat read failed: No such file or directory (os \
                 error 2)\n"
            ),
            "{rendered}"
        );
    }
}
