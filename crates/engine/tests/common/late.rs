//! the late steps a test holds the engine to. the trace's rule finds every step that started past
//! its reasons by more than the scheduling bound, and a step whose thread the system kept off a
//! CPU meets it with nothing of Shikumi's holding it: the gate runs the whole suite at once, so a
//! runnable runtime thread can wait its turn for longer than the bound.

use shikumi_trace::{Late, Span};

/// how far past its reasons a step has to start for a test to call it the engine's: far above
/// what a loaded machine's scheduling adds, and far below the waits the tests plant or guard.
pub(crate) const FAR_NS: u64 = 50_000_000;

/// the steps of `spans` that started later than their reasons allow by [`FAR_NS`] or more.
pub(crate) fn far(spans: &[Span]) -> Vec<Late> {
    shikumi_trace::late(spans)
        .into_iter()
        .filter(|late| late.at_ns - late.allowed_ns >= FAR_NS)
        .collect()
}
