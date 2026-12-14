//! `bar checkpoints`: each timed Shikumi build's checkpoints of the state database's WAL, and its
//! owner's, from a job's kept traces: when each ran, how long, how far the WAL had grown and how
//! many of its pages it copied into the database file.

use std::path::{Path, PathBuf};

use shikumi_trace::{Line, Span, Step};

use crate::record::Record;

/// one checkpoint span, in its trace's time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    /// the build it was read from, its owner's marked so.
    pub build: String,
    pub from_ns: u64,
    pub to_ns: u64,
    /// the WAL's size in pages it found, and the pages it copied; none in a trace from before
    /// checkpoints said.
    pub wal_pages: Option<u32>,
    pub copied_pages: Option<u32>,
}

impl Checkpoint {
    /// what it says of the WAL's pages.
    pub(crate) fn pages(&self) -> String {
        match (self.wal_pages, self.copied_pages) {
            (Some(wal), Some(copied)) => format!("the WAL at {wal} pages, {copied} copied"),
            _ => "its pages not said".to_owned(),
        }
    }
}

/// every checkpoint span of `lines`, as `build` names it, in the order they started.
pub fn of(build: &str, lines: &[Line]) -> Vec<Checkpoint> {
    among(build, &crate::steps::spans(lines), 0)
}

/// every checkpoint among `spans`, as `build` names it, its times `offset_ns` after its trace's,
/// in the order they started.
pub(crate) fn among<'a>(
    build: &str,
    spans: impl IntoIterator<Item = &'a Span>,
    offset_ns: u64,
) -> Vec<Checkpoint> {
    let mut found: Vec<Checkpoint> = spans
        .into_iter()
        .filter(|span| span.step() == Step::Checkpoint)
        .map(|span| Checkpoint {
            build: build.to_owned(),
            from_ns: offset_ns + span.start_ns(),
            to_ns: offset_ns + span.end_ns(),
            wal_pages: span.wal_pages(),
            copied_pages: span.copied_pages(),
        })
        .collect();
    found.sort_by_key(|checkpoint| checkpoint.from_ns);
    found
}

/// every timed Shikumi build's checkpoints in `records`, and its owner's where its trace was
/// kept beside it, from the traces the job kept in `traces`.
pub fn read_job(records: &[Record], traces: &Path) -> Result<Vec<Checkpoint>, String> {
    crate::traces::each_kept(records, traces, |record, kept| {
        let build = kept.build(record);
        let mut found = of(&build, &kept.lines);
        let owner = PathBuf::from(format!("{}.ingest", kept.path.display()));
        if owner.exists() {
            let lines = crate::traces::read_file(&owner)?.lines;
            found.extend(of(&format!("{build}, its owner"), &lines));
        }
        Ok(found)
    })
}

/// each checkpoint, one line a checkpoint.
pub fn render(checkpoints: &[Checkpoint]) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let mut out = String::new();
    for checkpoint in checkpoints {
        out.push_str(&format!(
            "{}: checkpoint {:.3} ms, from {:.3} to {:.3} ms, {}\n",
            checkpoint.build,
            ms(checkpoint.to_ns - checkpoint.from_ns),
            ms(checkpoint.from_ns),
            ms(checkpoint.to_ns),
            checkpoint.pages(),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use shikumi_trace::{Release, Span};

    use super::*;

    const MS: u64 = 1_000_000;

    fn span(step: Step, from: u64, to: u64) -> Span {
        Span::new(step, None, from * MS, to * MS, vec![Release::Start]).unwrap()
    }

    // a build's checkpoint span comes back with its times, the WAL's pages and the pages it
    // copied, and every other span is passed over; one from a trace before checkpoints said its
    // pages has none.
    #[test]
    fn a_build_s_checkpoint_comes_back_with_its_pages() {
        let lines = [
            Line::Span(span(Step::State, 0, 10)),
            Line::Span(
                span(Step::Checkpoint, 120, 180).with_detail(shikumi_trace::SpanDetail {
                    wal_pages: Some(1538),
                    copied_pages: Some(1500),
                    ..shikumi_trace::SpanDetail::default()
                }),
            ),
            Line::Span(span(Step::Checkpoint, 200, 201)),
        ];
        let read = of("round 0 cold c", &lines);
        assert_eq!(
            read,
            [
                Checkpoint {
                    build: "round 0 cold c".to_owned(),
                    from_ns: 120 * MS,
                    to_ns: 180 * MS,
                    wal_pages: Some(1538),
                    copied_pages: Some(1500),
                },
                Checkpoint {
                    build: "round 0 cold c".to_owned(),
                    from_ns: 200 * MS,
                    to_ns: 201 * MS,
                    wal_pages: None,
                    copied_pages: None,
                },
            ]
        );
        let rendered = render(&read);
        assert!(
            rendered.contains(
                "round 0 cold c: checkpoint 60.000 ms, from 120.000 to 180.000 ms, the WAL at 1538 \
                 pages, 1500 copied\n"
            ),
            "{rendered}"
        );
        assert!(rendered.contains("its pages not said"), "{rendered}");
    }
}
