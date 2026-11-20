//! a worker hold: the daemon's temporary roots on connections of the hold's own, its lanes. every
//! task that grows a lane queues its paths, and whichever finds the lane's connection free takes
//! it, sends what every queued task asked for as one request, and hands each task its part of the
//! answer, so no lock is held while the daemon answers. a daemon answers one connection's requests
//! one after another, so a grow worth several connections spreads over as many lanes, each a
//! daemon process of its own, and every lane's roots last as long as the hold.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use shikumi_derivation::{StoreDir, StorePath};
use tokio::sync::{OnceCell, oneshot};

use super::connection::Connection;
use super::exchange;
use super::wire::op;
use crate::TransportError;

/// a [`crate::WorkerStore`]'s hold. a lane's connection opens on the first call that grows it,
/// and the daemon drops its temporary roots when the hold is dropped and the connection closes:
/// each connection is a daemon process of its own, whose temporary roots file goes with its store
/// (`LocalStore::~LocalStore` in CppNix 2.35.3 `src/libstore/local-store.cc`, and in Lix 2.95.4
/// and 2.96.0 `lix/libstore/local-store.cc`).
#[derive(Default)]
pub struct WorkerHold {
    lanes: Mutex<Vec<Arc<OnceCell<Held>>>>,
}

impl std::fmt::Debug for WorkerHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lanes = self.lanes.lock().expect("no panic holds a hold's lanes");
        f.debug_struct("WorkerHold")
            .field(
                "open",
                &lanes.iter().filter(|lane| lane.initialized()).count(),
            )
            .finish_non_exhaustive()
    }
}

struct Held {
    state: Mutex<State>,
}

struct State {
    /// the connection, when no task is using it.
    connection: Option<Connection>,
    /// what tasks have asked for and nobody has sent yet.
    queue: Vec<Asked>,
    /// a request stopped part way through, by an error or by its task being dropped, and left the
    /// connection mid-reply. its temporary roots stay until the hold goes, but nothing more can be
    /// sent on it.
    broken: bool,
}

struct Asked {
    paths: Vec<StorePath>,
    answer: oneshot::Sender<Result<BTreeSet<StorePath>, String>>,
}

impl WorkerHold {
    /// a duplicate of each of the hold's connections, for a process that takes its temporary
    /// roots over: each connection is a daemon process of its own, which keeps them while any
    /// process has the connection open. none where a connection isn't a local daemon's socket, as
    /// over `ssh-ng`, or is in use by a call, since then the hold can't be handed over whole.
    pub fn sockets(&self) -> Option<std::io::Result<Vec<std::os::fd::OwnedFd>>> {
        let lanes = self.lanes.lock().expect("no panic holds a hold's lanes");
        let mut sockets = Vec::new();
        for held in lanes.iter().filter_map(|lane| lane.get()) {
            let state = held.lock();
            let socket = state.connection.as_ref()?.socket.as_ref()?;
            sockets.push(socket.try_clone());
        }
        Some(sockets.into_iter().collect())
    }

    /// adds `paths` to the hold, spread over `lanes` of its connections, and returns which are
    /// valid, opening a lane's connection with `open` on its first call. a grow on one lane goes
    /// to the first, which every small grow shares.
    pub(super) async fn grow<F>(
        &self,
        dir: &StoreDir,
        paths: &[StorePath],
        lanes: usize,
        open: impl Fn() -> F,
        endpoint: impl std::fmt::Display + Copy,
    ) -> Result<BTreeSet<StorePath>, TransportError>
    where
        F: Future<Output = Result<Connection, TransportError>>,
    {
        let lanes = lanes.clamp(1, paths.len().max(1));
        let taken: Vec<Arc<OnceCell<Held>>> = {
            let mut held = self.lanes.lock().expect("no panic holds a hold's lanes");
            while held.len() < lanes {
                held.push(Arc::default());
            }
            held[..lanes].to_vec()
        };
        let size = paths.len().div_ceil(lanes).max(1);
        let answers = crate::jobs::join_all(
            taken
                .iter()
                .zip(paths.chunks(size))
                .map(|(lane, part)| grow_on(lane, dir, part, open(), endpoint))
                .collect(),
        )
        .await?;
        Ok(answers.into_iter().flatten().collect())
    }
}

/// adds `paths` to `lane` and returns which are valid, opening its connection with `open` if this
/// is its first call.
async fn grow_on(
    lane: &OnceCell<Held>,
    dir: &StoreDir,
    paths: &[StorePath],
    open: impl Future<Output = Result<Connection, TransportError>>,
    endpoint: impl std::fmt::Display,
) -> Result<BTreeSet<StorePath>, TransportError> {
    let held = lane
        .get_or_try_init(|| async {
            Ok::<_, TransportError>(Held {
                state: Mutex::new(State {
                    connection: Some(open.await?),
                    queue: Vec::new(),
                    broken: false,
                }),
            })
        })
        .await?;
    let broken = || {
        TransportError::Unsupported(format!(
            "a hold on {endpoint} stopped part way through an earlier call, so its connection can't be read again"
        ))
    };
    let (answer, answered) = oneshot::channel();
    let free = {
        let mut state = held.lock();
        if state.broken {
            return Err(broken());
        }
        state.queue.push(Asked {
            paths: paths.to_vec(),
            answer,
        });
        state.connection.take()
    };
    if let Some(connection) = free {
        let mut sending = Sending {
            held,
            connection: Some(connection),
        };
        sending.send_queued(dir).await;
    }
    match answered.await {
        Ok(answer) => answer.map_err(TransportError::Unsupported),
        // the task sending this request was dropped part way, which broke the connection.
        Err(_) => Err(broken()),
    }
}

impl Held {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("no panic holds a hold's state")
    }
}

/// a task's turn with the connection. dropped part way through a request, it marks the hold
/// broken and drops every queued request, whose tasks then fail rather than wait.
struct Sending<'a> {
    held: &'a Held,
    connection: Option<Connection>,
}

impl Sending<'_> {
    /// sends everything queued, a batch at a time, until the queue is empty, then puts the
    /// connection back.
    async fn send_queued(&mut self, dir: &StoreDir) {
        loop {
            let batch = {
                let mut state = self.held.lock();
                if state.queue.is_empty() {
                    state.connection = self.connection.take();
                    return;
                }
                std::mem::take(&mut state.queue)
            };
            let paths: Vec<StorePath> = batch
                .iter()
                .flat_map(|asked| asked.paths.iter().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let connection = self
                .connection
                .as_mut()
                .expect("a turn holds the connection");
            match request(connection, dir, &paths).await {
                Ok(valid) => {
                    for asked in batch {
                        let mine = asked
                            .paths
                            .iter()
                            .filter(|path| valid.contains(*path))
                            .cloned()
                            .collect();
                        // a task that stopped waiting has nothing left to tell.
                        let _ = asked.answer.send(Ok(mine));
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    for asked in batch {
                        let _ = asked.answer.send(Err(message.clone()));
                    }
                    // what's left of the reply is still on the stream; drop marks it broken.
                    return;
                }
            }
        }
    }
}

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            let mut state = self.held.lock();
            // kept open, so its temporary roots stay until the hold goes.
            state.connection = Some(connection);
            state.broken = true;
            state.queue.clear();
        }
    }
}

/// a temporary root per path, then a validity query, on the hold's connection. a daemon that's
/// collecting takes a new temporary root into the collection's live set before answering
/// (`addTempRoot` in CppNix 2.35.3 `src/libstore/gc.cc`), so the validity answered after it is one
/// the collection respects.
async fn request(
    connection: &mut Connection,
    dir: &StoreDir,
    paths: &[StorePath],
) -> Result<BTreeSet<StorePath>, TransportError> {
    let Connection { reader, writer, .. } = connection;
    let write = async {
        for path in paths {
            writer
                .message
                .u64(op::ADD_TEMP_ROOT)
                .string(&dir.display(path));
            writer.send().await?;
        }
        writer
            .message
            .u64(op::QUERY_VALID_PATHS)
            .paths(dir, paths.iter())
            .u64(0);
        writer.flush().await
    };
    let read = async {
        for _ in paths {
            reader.finish_work("add a temporary root").await?;
            reader.decoder.u64().await?;
        }
        reader.finish_work("query validity").await?;
        reader.decoder.paths::<BTreeSet<StorePath>>(dir).await
    };
    exchange(write, read).await
}
