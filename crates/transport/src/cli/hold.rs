//! the CLI transport's holds. the CLI keeps no daemon connection between commands, so a hold keeps
//! one process of its own instead. it's `nix-store --serve --write`, the store server Nix's legacy
//! `ssh://` stores run, speaking the serve protocol over its stdin and stdout.
//!
//! asked which of a set of paths are valid with `lock` set, the server takes a temporary root on
//! every one of them first, valid or not yet. it keeps those roots until it exits (`opServe` in
//! CppNix 2.35.3 and Determinate Nix 3.24.2 `src/nix/nix-store/nix-store.cc`, and in Lix 2.95.4
//! and 2.96.0 `lix/legacy/nix-store.cc`). so a path held before it's added or built stays held
//! through every process that adds, builds or reads it.
//!
//! the process ends when the hold is dropped, and also when its holder dies however it dies. the
//! kernel closes the holder's end of the pipe, and the server reads the end of its input and
//! exits. its daemon connection's temporary roots go with it.

use std::collections::BTreeSet;
use std::process::Stdio;
use std::sync::Arc;

use shikumi_derivation::{StoreDir, StorePath};
use shikumi_parallel::process::{Child, ChildStdin, ChildStdout, OnDrop};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

use crate::TransportError;
use crate::worker::wire::{Decoder, Encoder};

/// the serve protocol's greeting words (`SERVE_MAGIC_1` and `SERVE_MAGIC_2` in CppNix 2.35.3
/// `src/libstore/include/nix/store/serve-protocol.hh` and Lix 2.95.4
/// `lix/libstore/serve-protocol.hh`).
const MAGIC_CLIENT: u64 = 0x390c_9deb;
const MAGIC_SERVER: u64 = 0x5452_eecb;
/// 2.5. every implementation's server speaks it or later (CppNix 2.8, Lix 2.7), and a query of
/// valid paths has the same layout at every 2.x version.
const VERSION: u64 = 2 << 8 | 5;
const QUERY_VALID_PATHS: u64 = 1;

const COMMAND: &str = "nix-store --serve --write";

/// a [`crate::CliStore`]'s hold: a store server of its own, started by the first call that grows
/// the hold.
#[derive(Default)]
pub struct CliHold {
    server: Mutex<Option<Server>>,
}

impl std::fmt::Debug for CliHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CliHold").finish_non_exhaustive()
    }
}

struct Server {
    /// killed when the hold goes, which a closed stdin would end anyway.
    _child: Child,
    stdin: ChildStdin,
    decoder: Decoder<BufReader<ChildStdout>>,
}

impl CliHold {
    /// adds `paths` to the hold and returns which are valid, starting the hold's server if this
    /// is its first call. calls made at once take turns, since the server answers one query at a
    /// time.
    pub(super) async fn grow(
        &self,
        dir: &StoreDir,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        let mut server = self.server.lock().await;
        if server.is_none() {
            *server = Some(Server::start().await?);
        }
        let running = server.as_mut().expect("the server was just started");
        let answer = running.query(dir, paths).await;
        if answer.is_err() {
            // whatever was left on its stream can't be read past, and the roots it took go with
            // it. the next call starts a fresh server.
            *server = None;
        }
        answer
    }
}

impl Server {
    async fn start() -> Result<Self, TransportError> {
        let mut command = shikumi_descriptors::command("nix-store");
        command
            .args(["--serve", "--write"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = shikumi_parallel::process::spawn(command, OnDrop::Kill)
            .await
            .map_err(|source| TransportError::Spawn {
                program: "nix-store".to_owned(),
                source,
            })?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let mut server = Self {
            _child: child,
            stdin,
            decoder: Decoder::new(BufReader::new(stdout), Arc::from(COMMAND)),
        };
        server.send(Encoder::default().u64(MAGIC_CLIENT)).await?;
        let magic = server.decoder.u64().await?;
        if magic != MAGIC_SERVER {
            return Err(server.decoder.protocol(format!(
                "{magic:#x} where the serve protocol's greeting belongs"
            )));
        }
        let version = server.decoder.u64().await?;
        if version >> 8 != VERSION >> 8 {
            return Err(server.decoder.protocol(format!(
                "serve protocol {version:#x}, where 2.x was expected"
            )));
        }
        server.send(Encoder::default().u64(VERSION)).await?;
        Ok(server)
    }

    async fn send(&mut self, message: &Encoder) -> Result<(), TransportError> {
        let written = async {
            self.stdin.write_all(&message.bytes).await?;
            self.stdin.flush().await
        };
        written.await.map_err(|source| TransportError::Connection {
            endpoint: COMMAND.to_owned(),
            source,
        })
    }

    /// a temporary root on every path, then which are valid, in one query.
    async fn query(
        &mut self,
        dir: &StoreDir,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        let mut message = Encoder::default();
        message
            .u64(QUERY_VALID_PATHS)
            .u64(1)
            .u64(0)
            .paths(dir, paths.iter());
        self.send(&message).await?;
        self.decoder.paths(dir).await
    }
}
