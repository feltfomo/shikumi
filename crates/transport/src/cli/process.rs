//! running CLI invocations, one process each, killed if its caller is dropped, with arguments
//! split into batches that fit one command line.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::process::{Output, Stdio};
use std::task::{Context, Poll};

use shikumi_parallel::process::{Child, ChildStdout, OnDrop};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, ReadBuf,
};

use super::Logged;
use crate::{LOG_BYTES, TransportError};

/// how many argument bytes one invocation carries. Linux allows far more, but a batch this size
/// already amortizes the process start, and staying low keeps clear of `ARG_MAX` on macOS.
const ARGUMENT_BYTES: usize = 128 * 1024;

/// runs a command to completion and returns its stdout, or its stderr in the error when it fails.
pub(crate) async fn run(
    program: &str,
    args: &[String],
    stdin: Option<Vec<u8>>,
) -> Result<Vec<u8>, TransportError> {
    let output = ended(program, args, stdin).await?;
    if !output.status.success() {
        return Err(TransportError::Failed {
            command: describe(program, args),
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            openings: Box::default(),
        });
    }
    Ok(output.stdout)
}

/// runs `nix-store --realise` with `args` and gives its stdout, the paths it realised. `logged`
/// hears what it logs as it comes, whether it fails or not.
pub(super) async fn realise(
    args: &[String],
    logged: &mut Logged,
) -> Result<Vec<u8>, TransportError> {
    let program = "nix-store";
    let args: Vec<String> = ["--realise", "--log-format", "internal-json"]
        .map(str::to_owned)
        .into_iter()
        .chain(args.iter().cloned())
        .collect();
    let failed = |source| TransportError::Spawn {
        program: program.to_owned(),
        source,
    };
    let mut command = shikumi_descriptors::command(program);
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = shikumi_parallel::process::spawn(command, OnDrop::Kill)
        .await
        .map_err(failed)?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let mut paths = Vec::new();
    let (read, plain) = tokio::join!(
        stdout.read_to_end(&mut paths),
        heard(BufReader::new(stderr), logged)
    );
    read.map_err(failed)?;
    let plain = plain.map_err(failed)?;
    let status = child.wait().await.map_err(failed)?;
    if status.success() {
        return Ok(paths);
    }
    Err(TransportError::Failed {
        command: describe(program, &args),
        status,
        stderr: plain,
        openings: logged.logs.openings(),
    })
}

/// has `logged` hear each event `stderr` gives, and gives what Nix would have printed there without
/// the structured log, its last lines up to [`LOG_BYTES`], since a failure says why at its end.
async fn heard(mut stderr: impl AsyncBufRead + Unpin, logged: &mut Logged) -> io::Result<String> {
    let (mut line, mut plain, mut bytes) = (Vec::new(), VecDeque::new(), 0);
    while stderr.read_until(b'\n', &mut line).await? > 0 {
        let bare = line.strip_suffix(b"\n").unwrap_or(&line);
        if let Some(event) = shikumi_nixlog::event(bare) {
            logged.hear(event);
        }
        if let Some(text) = shikumi_nixlog::plain(bare) {
            bytes += text.len();
            plain.push_back(text);
        }
        while bytes > LOG_BYTES && plain.len() > 1 {
            bytes -= plain.pop_front().map_or(0, |gone| gone.len());
        }
        line.clear();
    }
    Ok(plain.into_iter().collect())
}

/// runs a command to completion, whether it succeeds or not.
async fn ended(
    program: &str,
    args: &[String],
    stdin: Option<Vec<u8>>,
) -> Result<Output, TransportError> {
    let mut command = shikumi_descriptors::command(program);
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = shikumi_parallel::process::spawn(command, OnDrop::Kill)
        .await
        .map_err(|source| TransportError::Spawn {
            program: program.to_owned(),
            source,
        })?;
    // stdin is written while the output is read, so a child that answers before it has read
    // everything can't deadlock against a full pipe. the pipe closes when the write finishes.
    let pipe = child.stdin.take();
    let feed = async move {
        match (pipe, stdin) {
            (Some(mut pipe), Some(bytes)) => pipe.write_all(&bytes).await,
            _ => Ok(()),
        }
    };
    let (fed, output) = tokio::join!(feed, child.wait_with_output());
    let failed = |source| TransportError::Spawn {
        program: program.to_owned(),
        source,
    };
    let output = output.map_err(failed)?;
    // a command that failed says why itself, whatever it left unread.
    if output.status.success() {
        fed.map_err(failed)?;
    }
    Ok(output)
}

/// starts a command whose stdout is read as it's produced. the process is killed if the reader is
/// dropped before it ends, and its stderr goes to this process's, so a failure's own message
/// reaches whoever runs it.
pub(crate) async fn stream(program: &str, args: &[String]) -> io::Result<Streamed> {
    let mut command = shikumi_descriptors::command(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = shikumi_parallel::process::spawn(command, OnDrop::Kill).await?;
    let stdout = child.stdout.take().expect("stdout is piped");
    Ok(Streamed {
        _child: child,
        stdout,
    })
}

pub(crate) struct Streamed {
    _child: Child,
    stdout: ChildStdout,
}

impl AsyncRead for Streamed {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stdout).poll_read(cx, buf)
    }
}

/// a command line short enough for an error message.
pub(crate) fn describe(program: &str, args: &[String]) -> String {
    const SHOWN: usize = 4;
    let mut out = program.to_owned();
    for arg in args.iter().take(SHOWN) {
        out.push(' ');
        out.push_str(arg);
    }
    if args.len() > SHOWN {
        out.push_str(&format!(" ... ({} more)", args.len() - SHOWN));
    }
    out
}

/// splits items into batches whose arguments stay under the per-invocation budget. an item larger
/// than the budget gets a batch of its own rather than being refused.
pub(crate) fn batches<T>(items: Vec<T>, arg_len: impl Fn(&T) -> usize) -> Vec<Vec<T>> {
    let mut out = Vec::new();
    let mut current = Vec::new();
    let mut bytes = 0;
    for item in items {
        let len = arg_len(&item) + 1;
        if !current.is_empty() && bytes + len > ARGUMENT_BYTES {
            out.push(std::mem::take(&mut current));
            bytes = 0;
        }
        bytes += len;
        current.push(item);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hears(stderr: &str) -> (String, Logged) {
        let mut logged = Logged::of(["/nix/store/abc-a.drv".to_owned()]);
        let plain = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(heard(stderr.as_bytes(), &mut logged))
            .unwrap();
        (plain, logged)
    }

    const BUILDING: &str = concat!(
        r#"@nix {"action":"start","fields":["/nix/store/abc-a.drv","",1,1],"id":7,"level":3,"text":"building '/nix/store/abc-a.drv'","type":105}"#,
        "\n",
    );

    // a failed build says what `nix-store` prints without the structured log it's asked for, since
    // that's what a person reads, and what tells a Lix check whose bytes differ. what its builders
    // printed comes back beside the failure.
    #[test]
    fn a_structured_log_gives_what_the_plain_command_prints_and_each_target_s_lines() {
        let (plain, mut logged) = hears(&format!(
            "{BUILDING}{}\n{}\n",
            r#"@nix {"action":"result","fields":["compiling"],"id":7,"type":101}"#,
            r#"@nix {"action":"msg","level":0,"msg":"error: derivation may not be deterministic"}"#,
        ));
        assert_eq!(
            plain,
            "building '/nix/store/abc-a.drv'...\ncompiling\n\
             error: derivation may not be deterministic\n"
        );
        let log = logged.logs.take("/nix/store/abc-a.drv").unwrap();
        assert_eq!(log.text(), "compiling\n");
    }

    // what's kept of a log stays within its bound however much is printed: a target's from its
    // first line, and a failure's words to their last. a build of no target's is kept nowhere.
    #[test]
    fn what_is_kept_of_a_long_log_stays_within_its_bound() {
        let line = |id: u64, text: &str| {
            format!(r#"@nix {{"action":"result","fields":["{text}"],"id":{id},"type":101}}"#) + "\n"
        };
        let long = "x".repeat(LOG_BYTES / 4);
        let mut stderr = format!(
            "{BUILDING}{}",
            BUILDING.replace("abc-a", "abc-b").replace(":7", ":8")
        );
        stderr.push_str(&line(7, "the first"));
        for _ in 0..8 {
            stderr.push_str(&line(7, &long));
            stderr.push_str(&line(8, &long));
        }
        stderr.push_str("error: the last\n");
        let (plain, mut logged) = hears(&stderr);
        assert!(plain.len() <= LOG_BYTES && plain.ends_with("error: the last\n"));
        let log = logged.logs.take("/nix/store/abc-a.drv").unwrap();
        assert_eq!((log.first(), log.dropped()), (Some("the first"), 5));
        assert!(logged.logs.take("/nix/store/abc-b.drv").is_none());
    }

    #[test]
    fn batches_split_at_the_byte_budget_and_keep_order() {
        let items: Vec<usize> = (0..10).collect();
        let out = batches(items, |_| ARGUMENT_BYTES / 4);
        assert_eq!(
            out,
            vec![vec![0, 1, 2], vec![3, 4, 5], vec![6, 7, 8], vec![9]]
        );
    }

    #[test]
    fn an_oversized_item_gets_its_own_batch() {
        let out = batches(vec![1, 2], |_| ARGUMENT_BYTES * 2);
        assert_eq!(out, vec![vec![1], vec![2]]);
    }

    #[test]
    fn a_failing_command_reports_its_stderr() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let args = vec!["-c".to_owned(), "echo nope >&2; exit 3".to_owned()];
        match runtime.block_on(run("sh", &args, None)) {
            Err(TransportError::Failed { stderr, .. }) => assert_eq!(stderr, "nope\n"),
            other => panic!("expected a failure carrying stderr, got {other:?}"),
        }
    }

    #[test]
    fn stdin_reaches_the_command() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let out = runtime
            .block_on(run("cat", &[], Some(b"through".to_vec())))
            .unwrap();
        assert_eq!(out, b"through");
    }
}
