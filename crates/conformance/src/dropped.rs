//! an add dropped part way, as a build's handover stops its adds in flight, and the same path added
//! again on another connection, as a build that can't hand over then adds what's left itself. the
//! second add has to be answered within the operation deadline whatever the daemon made of the
//! first: a daemon worker still holding the path's lock for a client that has gone would leave it
//! waiting.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use shikumi_derivation::{NarNode, References};
use shikumi_transport::{SourceNar, StoreTransport};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::oneshot;

use crate::HarnessError;
use crate::engine::Context;
use crate::report::Report;

/// the bytes of the path's one file: more than the worker transport's frame, so the first frame
/// leaves the daemon reading the rest of the NAR.
const SIZE: usize = 1 << 20;

/// how much of the NAR the dropped add gives before it stops yielding, and how long it waits
/// for that to reach the daemon before it's dropped.
const FIRST: usize = 128 << 10;
const SETTLE: Duration = Duration::from_millis(500);

/// a NAR that yields its first [`FIRST`] bytes, says so, and then never yields again, as an add
/// a handover stops part way through stalls.
#[derive(Debug)]
struct Stalled {
    bytes: Arc<[u8]>,
    at: usize,
    said: Option<oneshot::Sender<()>>,
}

impl AsyncRead for Stalled {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.at >= FIRST {
            if let Some(said) = self.said.take() {
                let _ = said.send(());
            }
            return Poll::Pending;
        }
        let end = FIRST.min(self.at + buffer.remaining());
        buffer.put_slice(&self.bytes[self.at..end]);
        self.at = end;
        Poll::Ready(Ok(()))
    }
}

/// the case, through `store`.
pub(crate) async fn run<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    report: &mut Report,
) -> Result<(), HarnessError> {
    // bytes that don't repeat in any short stretch, so nothing on the way makes them smaller; the
    // path is the run's own through its salted name.
    let mut contents = Vec::with_capacity(SIZE);
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    while contents.len() < SIZE {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        contents.extend_from_slice(&state.to_le_bytes());
    }
    let nar = NarNode::regular(false, contents).to_nar()?;
    let name = context.salt.name("dropped-add")?;
    let address = context
        .dir
        .source_address(&name, nar.hash, References::default())?;
    let path = address.path().clone();
    let bytes: Arc<[u8]> = nar.bytes.into();
    let (said, first) = oneshot::channel();
    let dropped = store.add_sources(vec![SourceNar {
        address: address.clone(),
        nar_size: bytes.len() as u64,
        nar: Box::new(Stalled {
            bytes: bytes.clone(),
            at: 0,
            said: Some(said),
        }),
    }]);
    // the add goes until its NAR stalls and its first frames have had time to reach the daemon,
    // and is then dropped with its connection.
    tokio::select! {
        added = dropped => {
            added?;
            return Err(HarnessError::Usage(
                "an add whose NAR never ended was answered".to_owned(),
            ));
        }
        _ = async {
            let _ = first.await;
            tokio::time::sleep(SETTLE).await;
        } => {}
    }
    let again = store
        .add_sources(vec![SourceNar {
            address,
            nar_size: bytes.len() as u64,
            nar: Box::new(std::io::Cursor::new(bytes)),
        }])
        .await;
    report.push(
        "dropped-add",
        "a path added again after an add of it was dropped part way",
        "added",
        match again {
            Ok(()) => "added".to_owned(),
            Err(error) => format!("failed: {error}"),
        },
    );
    let valid = store.query_valid(std::slice::from_ref(&path)).await?;
    report.push(
        "dropped-add",
        "the path, after",
        "in the store",
        if valid.contains(&path) {
            "in the store"
        } else {
            "not in the store"
        },
    );
    Ok(())
}
