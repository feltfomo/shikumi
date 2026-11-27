//! what a span of a finished trace waited on, through the spans whose end let it start, for the
//! tests that ask what a step's wait was without naming every span between.

use shikumi_trace::Span;

/// every span `spans[from]` waited on, directly or through the spans it waited on, each once, by
/// its place among `spans`.
pub(crate) fn on(spans: &[Span], from: usize) -> Vec<usize> {
    let mut seen = vec![false; spans.len()];
    let mut waiting: Vec<usize> = spans[from].after().map(|span| span.index()).collect();
    let mut found = Vec::new();
    while let Some(at) = waiting.pop() {
        if std::mem::replace(&mut seen[at], true) {
            continue;
        }
        found.push(at);
        waiting.extend(spans[at].after().map(|span| span.index()));
    }
    found
}
