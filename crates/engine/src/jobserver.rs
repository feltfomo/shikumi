//! the owned sandbox's jobserver: one pool of tokens per build, a token per core, which every program
//! the build runs and their threads share. why it exists and what crosses into the sandbox is in
//! docs/explanation/architecture.md, under Execution.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;

/// where a program in the owned sandbox finds the pool.
pub(crate) const IN_SANDBOX: &str = "/.shikumi-jobserver";

/// a build's pool, a named FIFO holding a byte per token not taken. it goes with its build, so a
/// token a killed program took with it is lost to that build alone.
#[derive(Debug)]
pub(crate) struct Jobserver {
    path: PathBuf,
    reader: tokio::sync::Mutex<pipe::Receiver>,
    /// written only a byte at a time and never more than the pool holds, so a write never has to
    /// wait and a dropped token can go back without an await.
    writer: Mutex<pipe::Sender>,
}

/// a token taken from the pool, which goes back when it's dropped: when its program has ended, or
/// when the run waiting on that program is dropped with its build.
#[derive(Debug)]
pub(crate) struct Token<'a> {
    jobserver: &'a Jobserver,
}

impl Jobserver {
    /// a pool of `tokens` at `path`, a FIFO made there.
    pub(crate) async fn new(path: &Path, tokens: usize) -> std::io::Result<Self> {
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(std::io::Error::other)?;
        // SAFETY: mkfifo reads the null-terminated path, which lives for the call.
        if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // opened for reading and writing both, so neither end ever sees the other closed.
        let reader = pipe::OpenOptions::new()
            .read_write(true)
            .open_receiver(path)?;
        let mut writer = pipe::OpenOptions::new()
            .read_write(true)
            .open_sender(path)?;
        writer.write_all(&vec![b'|'; tokens]).await?;
        Ok(Self {
            path: path.to_owned(),
            reader: tokio::sync::Mutex::new(reader),
            writer: Mutex::new(writer),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// what tells a program in the owned sandbox where the pool is: GNU make's `fifo:` form,
    /// which the jobserver crate rustc and the `cc` crate use reads from `CARGO_MAKEFLAGS`
    /// (jobserver 0.1.35 `src/unix.rs`, `from_fifo`).
    pub(crate) fn makeflags() -> String {
        format!("-j --jobserver-auth=fifo:{IN_SANDBOX}")
    }

    /// waits for a token, for a program about to start: each running program holds one, as each
    /// of Cargo's jobs does (Cargo 0.100.0 `src/compiler/job_queue/mod.rs`), and rustc takes one
    /// more for each codegen thread beyond its own (rustc 1.99.0
    /// `rustc_codegen_ssa/src/back/write.rs`).
    pub(crate) async fn take(&self) -> std::io::Result<Token<'_>> {
        let mut byte = [0u8; 1];
        self.reader.lock().await.read_exact(&mut byte).await?;
        Ok(Token { jobserver: self })
    }
}

impl Drop for Token<'_> {
    fn drop(&mut self) {
        // the FIFO has room for every token, so this can't block; one that fails anyway costs the
        // build a core's worth of parallelism, and nothing more.
        let _ = self
            .jobserver
            .writer
            .lock()
            .expect("no panic holds the pool's writer")
            .try_write(b"|");
    }
}

impl Drop for Jobserver {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a pool of two hands out two tokens and makes a third taker wait until one comes back.
    #[test]
    fn a_taker_waits_while_every_token_is_out() {
        let directory = tempfile::tempdir().unwrap();
        shikumi_testing::runtime().block_on(async {
            let pool = Jobserver::new(&directory.path().join("jobs"), 2)
                .await
                .unwrap();
            let first = pool.take().await.unwrap();
            let _second = pool.take().await.unwrap();
            let third =
                tokio::time::timeout(std::time::Duration::from_millis(100), pool.take()).await;
            assert!(third.is_err(), "a third token came out of a pool of two");
            drop(first);
            tokio::time::timeout(std::time::Duration::from_secs(5), pool.take())
                .await
                .expect("a token given back never came out again")
                .unwrap();
        });
    }

    // a program's run is dropped with the build that started it, token and all, so the token
    // goes back as it's dropped; one that waited for its run to finish would be lost to the pool,
    // and with one core the next build would wait for it forever.
    #[test]
    fn a_token_dropped_with_its_run_goes_back_to_the_pool() {
        let directory = tempfile::tempdir().unwrap();
        shikumi_testing::runtime().block_on(async {
            let pool = Jobserver::new(&directory.path().join("jobs"), 1)
                .await
                .unwrap();
            drop(pool.take().await.unwrap());
            tokio::time::timeout(std::time::Duration::from_secs(5), pool.take())
                .await
                .expect("a token dropped without being given back was lost to the pool")
                .unwrap();
        });
    }
}
