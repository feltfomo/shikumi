//! a unit's program that waits inside its run until the test lets it go, so a test orders a
//! build's steps around that run by when it lets the program go, not by how long anything takes.

/// a shell script's opening that waits for SIGUSR1 in a shell of its own, which carries `token` as
/// its last argument, where [`let_go`] finds it.
pub(crate) fn waiting(token: &str) -> String {
    format!(
        "{{bb}} sh -c 'trap \"go=1\" USR1; while [ -z \"$go\" ]; do {{bb}} usleep 10000; done' {token}; "
    )
}

/// the waiting shell carrying `token`, if one is running.
pub(crate) fn program(token: &str) -> Option<u32> {
    shikumi_testing::running_with_argument(token.as_ref())
        .into_iter()
        .next()
}

/// lets the waiting program carrying `token` go, once it's running.
pub(crate) fn let_go(token: &str) {
    let pid = program(token)
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw);
    let pid = pid.expect("the waiting program runs");
    rustix::process::kill_process(pid, rustix::process::Signal::USR1)
        .expect("the waiting program takes its signal");
}
