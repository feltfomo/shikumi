use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

#[derive(Debug)]
pub enum TransportError {
    Spawn {
        program: String,
        source: io::Error,
    },
    Failed {
        command: String,
        status: ExitStatus,
        stderr: String,
        /// the first line each builder it ran for a target printed, whether or not `stderr` has it.
        openings: Box<[String]>,
    },
    /// the command succeeded but printed something this transport can't read.
    Output {
        command: String,
        detail: String,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// the implementation on the PATH, or the daemon at the other end, isn't one this transport
    /// speaks to, or the operation isn't one it can do there.
    Unsupported(String),
    /// reading from or writing to a daemon connection failed.
    Connection {
        endpoint: String,
        source: io::Error,
    },
    /// the daemon sent something the worker protocol doesn't allow at this point.
    Protocol {
        endpoint: String,
        detail: String,
    },
    /// reading a NAR that was being sent to the daemon failed.
    Nar {
        path: String,
        source: io::Error,
    },
    /// the daemon refused or failed an operation, in its own words, with the last lines it logged
    /// before it did.
    Daemon {
        endpoint: String,
        operation: &'static str,
        message: String,
        log: Vec<String>,
        /// the first line each builder it ran for a target printed, quoted by either or not.
        openings: Box<[String]>,
    },
}

impl TransportError {
    /// the error for a failed filesystem call on `path`, for `map_err`.
    pub fn io(path: &Path) -> impl FnOnce(io::Error) -> Self + '_ {
        move |source| Self::Io {
            path: path.to_owned(),
            source,
        }
    }

    /// the errno of this process's own system call that failed, where one did. a command's own
    /// failure and the daemon's own words carry none, whatever they say.
    pub fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Spawn { source, .. }
            | Self::Io { source, .. }
            | Self::Connection { source, .. }
            | Self::Nar { source, .. } => source.raw_os_error(),
            Self::Failed { .. }
            | Self::Output { .. }
            | Self::Unsupported(_)
            | Self::Protocol { .. }
            | Self::Daemon { .. } => None,
        }
    }

    /// this error without each builder's first line that `said` picks, for a caller whose builds
    /// start with a line that's its own, not a person's. a store gives a log in more than one
    /// place, its end quoted in a message and the CLI's whole beside that, and each loses the line
    /// once, so a program that prints the same words keeps its own.
    pub fn without_openings(mut self, said: impl Fn(&str) -> bool) -> Self {
        let openings = match &mut self {
            Self::Failed { openings, .. } | Self::Daemon { openings, .. } => {
                std::mem::take(openings)
            }
            _ => return self,
        };
        for opening in openings.iter().filter(|opening| said(opening)) {
            // by place, and there by whether a line is quoted.
            let mut left = [[true; 2]; 2];
            self.keeping(|place, line| {
                let left = &mut left[place][usize::from(line.trim_start().starts_with('>'))];
                let goes = *left && line.trim_end().ends_with(opening.trim_end());
                *left &= !goes;
                !goes
            });
        }
        self
    }

    /// this error without the lines `said` picks from what a store quotes of a builder's log, each
    /// given as the builder printed it.
    pub fn without(mut self, said: impl Fn(&str) -> bool) -> Self {
        self.keeping(|_, line| {
            let line = line.trim();
            !said(line.strip_prefix("> ").unwrap_or(line))
        });
        self
    }

    /// keeps the lines `keep` picks of what the store printed. it's told which of the error's
    /// places a line is in, its text or the log beside it.
    fn keeping(&mut self, mut keep: impl FnMut(usize, &str) -> bool) {
        let in_text = |text: &mut String, keep: &mut dyn FnMut(usize, &str) -> bool| {
            *text = text
                .split_inclusive('\n')
                .filter(|line| keep(0, line))
                .collect();
        };
        match self {
            Self::Failed { stderr, .. } => in_text(stderr, &mut keep),
            Self::Daemon { message, log, .. } => {
                in_text(message, &mut keep);
                log.retain(|line| keep(1, line));
            }
            Self::Spawn { .. }
            | Self::Output { .. }
            | Self::Io { .. }
            | Self::Unsupported(_)
            | Self::Connection { .. }
            | Self::Protocol { .. }
            | Self::Nar { .. } => {}
        }
    }

    pub(crate) fn output(command: &str, detail: impl fmt::Display) -> Self {
        Self::Output {
            command: command.to_owned(),
            detail: detail.to_string(),
        }
    }
}

/// a batch whose items wait on each other in a cycle has no item that can go first. Shikumi's own
/// batches can't hold one, since a path is hashed with what it refers to.
impl From<shikumi_parallel::batch::Cycle> for TransportError {
    fn from(cycle: shikumi_parallel::batch::Cycle) -> Self {
        Self::Unsupported(cycle.to_string())
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { program, source } => write!(f, "can't run '{program}': {source}"),
            Self::Failed {
                command,
                status,
                stderr,
                openings: _,
            } => write!(f, "'{command}' failed ({status}):\n{}", stderr.trim_end()),
            Self::Output { command, detail } => {
                write!(f, "'{command}' printed something unexpected: {detail}")
            }
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Unsupported(detail) => f.write_str(detail),
            Self::Connection { endpoint, source } => {
                write!(
                    f,
                    "the connection to the daemon at {endpoint} failed: {source}"
                )
            }
            Self::Protocol { endpoint, detail } => {
                write!(
                    f,
                    "the daemon at {endpoint} broke the worker protocol: {detail}"
                )
            }
            Self::Nar { path, source } => write!(f, "reading the NAR of '{path}': {source}"),
            Self::Daemon {
                endpoint,
                operation,
                message,
                log,
                openings: _,
            } => {
                write!(
                    f,
                    "the daemon at {endpoint} failed {operation}: {}",
                    message.trim_end()
                )?;
                if !log.is_empty() {
                    write!(f, "\nits last log lines:")?;
                    for line in log {
                        write!(f, "\n  {line}")?;
                    }
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for TransportError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn daemon(message: &str, log: &[&str], openings: &[&str]) -> TransportError {
        let owned = |lines: &[&str]| -> Vec<String> {
            lines.iter().map(|line| (*line).to_owned()).collect()
        };
        TransportError::Daemon {
            endpoint: "e".to_owned(),
            operation: "a build",
            message: message.to_owned(),
            log: owned(log),
            openings: owned(openings).into(),
        }
    }

    // a builder's own first line goes once from every place a store quotes it, under the prefix
    // it's quoted with. the same words printed later are the program's, and stay, as every other
    // line does.
    #[test]
    fn a_builder_s_opening_goes_and_a_program_that_prints_the_same_keeps_its_line() {
        let ours = |line: &str| line.contains("<ours>");
        let quoted = "builder failed;\n  last 3 log lines:\n  > <ours>\n  > theirs\n  > <ours>\n";
        let error = daemon(quoted, &["<ours>", "theirs", "<ours>"], &["<ours>"]);
        assert_eq!(
            error.without_openings(ours).to_string(),
            "the daemon at e failed a build: builder failed;\n  last 3 log lines:\n  > theirs\n  \
             > <ours>\nits last log lines:\n  theirs\n  <ours>"
        );
        // the log was longer than what's quoted of it, so its opening isn't there to go.
        let error = daemon("  > it said <ours>\n", &[], &["<ours> 1"]);
        assert_eq!(
            error.without_openings(ours).to_string(),
            "the daemon at e failed a build:   > it said <ours>"
        );
        let failed = |stderr: &str| TransportError::Failed {
            command: "nix-store".to_owned(),
            status: Default::default(),
            stderr: stderr.to_owned(),
            openings: vec!["<ours>".to_owned()].into(),
        };
        assert_eq!(
            failed("<ours>\nerror: theirs")
                .without_openings(ours)
                .to_string(),
            failed("error: theirs").to_string()
        );
        // the CLI prints a log as it comes and quotes its end once it fails.
        assert_eq!(
            failed("<ours>\ntheirs\n<ours>\nerror: failed\n  > <ours>\n  > theirs\n  > <ours>")
                .without_openings(ours)
                .to_string(),
            failed("theirs\n<ours>\nerror: failed\n  > theirs\n  > <ours>").to_string()
        );
    }

    // a line a caller's own program prints goes from everywhere a store quotes it, however often.
    #[test]
    fn a_line_left_out_goes_from_every_place_a_store_quotes_it() {
        let error = daemon(
            "failed:\n  > ran 1\n  > theirs\n",
            &["ran 1", "theirs"],
            &[],
        );
        assert_eq!(
            error.without(|line| line.starts_with("ran ")).to_string(),
            "the daemon at e failed a build: failed:\n  > theirs\nits last log lines:\n  theirs"
        );
    }
}
