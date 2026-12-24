//! whether an operation a case expects refused was refused. a refusal is the operation's error,
//! from a daemon or a Nix process that exited with it. a Nix process that ended on a signal
//! didn't refuse: it crashed, and the case says so, naming the signal.

use std::fmt::Display;
use std::os::unix::process::ExitStatusExt;

use shikumi_outputs::ReaddressError;
use shikumi_transport::TransportError;

use crate::HarnessError;

/// an error an operation a case expects refused can end with, and the transport's error under it,
/// where a Nix process's exit is.
pub(crate) trait Ended: Display {
    fn transport(&self) -> Option<&TransportError>;
}

impl Ended for TransportError {
    fn transport(&self) -> Option<&TransportError> {
        Some(self)
    }
}

impl Ended for ReaddressError {
    fn transport(&self) -> Option<&TransportError> {
        match self {
            Self::Transport(error) => Some(error),
            Self::State(_) | Self::SelfReference(_) => None,
        }
    }
}

impl Ended for HarnessError {
    fn transport(&self) -> Option<&TransportError> {
        match self {
            Self::Transport(error) => Some(error),
            _ => None,
        }
    }
}

/// the value a case records for an operation it expects refused that ended with `error`:
/// `refused`, or `ended on signal <n>` for a Nix process a signal ended. it says which on stderr,
/// with the error.
pub(crate) fn judged(case: &str, error: &impl Ended) -> String {
    let signal = match error.transport() {
        Some(TransportError::Failed { status, .. }) => status.signal(),
        _ => None,
    };
    match signal {
        Some(signal) => {
            eprintln!("{case}: ended on signal {signal}, which isn't a refusal: {error}");
            format!("ended on signal {signal}")
        }
        None => {
            eprintln!("{case}: refused as it should be: {error}");
            "refused".to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::ExitStatus;

    use super::*;

    fn failed(status: ExitStatus) -> TransportError {
        TransportError::Failed {
            command: "nix copy".to_owned(),
            status,
            stderr: String::new(),
            openings: Box::default(),
        }
    }

    // CppNix 2.36.1's `nix copy` aborted on an assertion in the wrong-address case, and the case
    // read the abort as the refusal it expects.
    #[test]
    fn a_nix_process_a_signal_ended_isn_t_a_refusal() {
        let aborted = failed(ExitStatus::from_raw(libc::SIGABRT));
        assert_eq!(judged("case", &aborted), "ended on signal 6");
        assert_eq!(
            judged(
                "case",
                &HarnessError::Transport(failed(ExitStatus::from_raw(libc::SIGKILL)))
            ),
            "ended on signal 9"
        );
    }

    #[test]
    fn an_error_a_process_exited_with_is_a_refusal() {
        // a status of exit code 1, as wait(2) encodes it.
        assert_eq!(
            judged("case", &failed(ExitStatus::from_raw(1 << 8))),
            "refused"
        );
        assert_eq!(
            judged("case", &TransportError::Unsupported("no".to_owned())),
            "refused"
        );
        assert_eq!(
            judged("case", &ReaddressError::SelfReference(Vec::new())),
            "refused"
        );
    }
}
