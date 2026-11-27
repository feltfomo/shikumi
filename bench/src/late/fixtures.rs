//! late steps, switches and wake lines the breakdown's tests plant.

use shikumi_trace::{
    Counted, Late, Lateness, Line, SpanId, Step, Unread, WakeLine, WakeSite, WakeSource, WokenBy,
};

use super::script::Switch;
use super::thread::Thread;
use crate::perf_data::Losses;

pub(super) const MS: u64 = 1_000_000;

pub(super) fn late(from_ms: u64, to_ms: u64) -> Late {
    Late {
        span: serde_json::from_value::<SpanId>(serde_json::json!(0)).unwrap(),
        step: Step::State,
        unit: None,
        what: Lateness::Started,
        allowed_ns: from_ms * MS,
        at_ns: to_ms * MS,
        counters: Counted::Unread(Unread::NoSpan),
    }
}

pub(super) fn switch(tid: i64, cpu: u32, at_ms: u64, kernel: &[&str]) -> Switch {
    Switch {
        comm: if tid == 7 { "shikumi" } else { "other" }.to_owned(),
        pid: tid,
        tid,
        cpu: Some(cpu),
        at_ns: at_ms * MS,
        kernel: kernel.iter().map(|frame| (*frame).to_owned()).collect(),
        user: Vec::new(),
    }
}

pub(super) fn wake(at_ms: u64, source: WakeSource) -> Line {
    Line::Wake(WakeLine {
        source,
        at_ns: at_ms * MS,
        by: None,
        site: None,
    })
}

/// an unpark at `at_ms` that a job woke, started at `site` where one's given.
pub(super) fn woken_from(at_ms: u64, by: WokenBy, site: Option<(&str, u32)>) -> Line {
    Line::Wake(WakeLine {
        source: WakeSource::Woke,
        at_ns: at_ms * MS,
        by: Some(by),
        site: site.map(|(file, line)| WakeSite {
            file: file.to_owned().into(),
            line: std::num::NonZeroU32::new(line).unwrap(),
        }),
    })
}

/// the thread `tid`'s stretches from switches read whole, with nothing lost.
pub(super) fn thread_of(switches: &[Switch], tid: i64, start_ns: u64) -> Thread {
    Thread::of_within(
        switches,
        tid,
        start_ns,
        &[(0, u64::MAX)],
        &Losses::default(),
    )
}
