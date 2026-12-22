//! the harness binary's own failures: a write its disk refuses, and a run that finds an earlier
//! one in its work directory never finished. each run here fails at once, before it touches a
//! store, since an empty PATH leaves it no `nix` to connect through.

#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::{Command, Output, Stdio};

use shikumi_conformance::report::{Document, Verdict};

/// a path shaped like a store path, which the harness's arguments are parsed as and never opened.
const PACKAGE: &str = "/nix/store/00000000000000000000000000000000-package";

/// the harness run in `work_dir` with `stdout`, with `--collect-garbage` and no `nix` to find.
fn run(work_dir: &Path, stdout: Stdio) -> Output {
    Command::new(env!("CARGO_BIN_EXE_shikumi-conformance"))
        .args(["--work-dir"])
        .arg(work_dir)
        .args([
            "--collect-garbage",
            "--busybox",
            &format!("{PACKAGE}/bin/busybox"),
            "--rustc",
            PACKAGE,
            "--rust-toolchain",
            PACKAGE,
            "--ripgrep",
            PACKAGE,
            "--ripgrep-vendor",
            PACKAGE,
            "--ripgrep-crates",
            PACKAGE,
        ])
        .env("PATH", "")
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

// a conformance VM's disk once filled during a run, and the report's print panicked before the
// run's own error reached stderr, which hid why the run had stopped. a refused write is the
// harness's own failure. it says which stream and why, after the run's error, and doesn't panic.
#[test]
fn a_report_the_disk_refuses_fails_the_run_naming_the_stream_after_its_error() {
    let work_dir = tempfile::tempdir().unwrap();
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = run(work_dir.path(), Stdio::from(full));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "a refused report should end the run as the harness's failure, not a panic: {stderr}"
    );
    let ran = stderr
        .find("shikumi-conformance: store transport:")
        .unwrap_or_else(|| panic!("the run's own error is missing: {stderr}"));
    let wrote = stderr
        .find("shikumi-conformance: writing stdout: No space left on device")
        .unwrap_or_else(|| panic!("the refused write isn't named: {stderr}"));
    assert!(
        ran < wrote,
        "the run's own error should come first: {stderr}"
    );
    assert!(
        !stderr.contains("panicked"),
        "the harness panicked: {stderr}"
    );
}

// a socket run once stopped before its closing collection, and the ssh run after it in the same
// VM then failed a check on what the first run had left valid, with nothing saying why. a run that
// finds an earlier one never finished says so, naming its transport, in a failing check.
#[test]
fn a_run_after_one_that_ended_early_says_so_in_a_failing_check() {
    let work_dir = tempfile::tempdir().unwrap();
    let first = run(work_dir.path(), Stdio::piped());
    assert_eq!(
        first.status.code(),
        Some(2),
        "the first run should end early"
    );
    let second = run(work_dir.path(), Stdio::piped());
    let report: Document = serde_json::from_slice(&second.stdout)
        .unwrap_or_else(|error| panic!("the second run's report doesn't read: {error}"));
    assert!(
        report.checks.iter().any(|row| row.case == "earlier-run"
            && row.verdict == Verdict::Fail
            && row.daemon == "ended early, before it finished (cli run)"),
        "the second run's report doesn't say the first ended early: {report:?}"
    );
}
