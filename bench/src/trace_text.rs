//! a trace's text for the bench's tests, written through the trace's own serializer: a header at
//! the trace crate's version and the lines after it, so a test's trace is one the trace crate
//! could have written.

use shikumi_contract::Text;
use shikumi_trace::{
    Header, Line, Release, Span, Step, TraceVersion, WaitKind, WaitLine, WakeSite,
};

/// a trace whose clock starts at `started_ns` on the machine's monotonic clock, with `lines`
/// after its header.
pub(crate) fn trace(started_ns: u64, lines: &[Line]) -> String {
    text(&[&[header(1, started_ns)], lines].concat())
}

/// a header at the trace crate's version, of a trace started `started_at_unix_ms` into the Unix
/// epoch and `started_at_monotonic_ns` on the machine's monotonic clock.
pub(crate) fn header(started_at_unix_ms: u64, started_at_monotonic_ns: u64) -> Line {
    Line::Header(Header {
        schema_version: TraceVersion,
        started_at_unix_ms,
        started_at_monotonic_ns,
    })
}

/// `lines` as a trace writes them, one JSON line each.
pub(crate) fn text(lines: &[Line]) -> String {
    let mut text = String::new();
    for line in lines {
        text.push_str(&serde_json::to_string(line).expect("a trace's line serializes"));
        text.push('\n');
    }
    text
}

/// a span of `step` for `unit`, or for the whole build, from `start_ns` to `end_ns`, released by
/// `released`.
pub(crate) fn span(
    step: Step,
    unit: Option<&str>,
    (start_ns, end_ns): (u64, u64),
    released: Vec<Release>,
) -> Span {
    Span::new(
        step,
        unit.map(|unit| Text::new(unit).expect("a test's unit is named")),
        start_ns,
        end_ns,
        released,
    )
    .expect("a test's span keeps the trace's rules")
}

/// [`span`] released by the command's start alone, as a trace's line.
pub(crate) fn started(step: Step, unit: Option<&str>, stretch: (u64, u64)) -> Line {
    Line::Span(span(step, unit, stretch, vec![Release::Start]))
}

/// a release by the data of the span at `span`, its place among the trace's spans. a span's
/// place is made only by recording it, so a test's is read as a trace writes it.
pub(crate) fn after(span: u32) -> Release {
    Release::After {
        span: serde_json::from_value(span.into()).expect("a span's place reads as a number"),
    }
}

/// a wait of `kind` from `site`, a file and line, on `what`, made for the watched task `task`,
/// asked, begun and ended at `times`.
pub(crate) fn waited(
    kind: WaitKind,
    site: Option<(&'static str, u32)>,
    what: Option<&str>,
    task: Option<u64>,
    times: (u64, u64, u64),
) -> Line {
    let site = site.map(|(file, line)| WakeSite {
        file: file.into(),
        line: std::num::NonZeroU32::new(line).expect("a site's line is past zero"),
    });
    let what = what.map(|what| Text::new(what).expect("a test's wait is on something named"));
    let wait =
        WaitLine::new(kind, site, what, times).expect("a test's wait keeps the trace's rules");
    Line::Wait(wait.with_task(task))
}
