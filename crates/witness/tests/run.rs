//! the program run as a derivation starts it, in front of a unit's own.

#![cfg(unix)]

use std::io::Write as _;
use std::process::{Command, Stdio};

// the unit's program gets its own arguments, name, environment and standard input, and its exit is
// the build's. the witness's line comes first, before anything of the unit's.
#[test]
fn the_unit_s_program_runs_as_if_it_had_been_started_alone() {
    let script = "echo \"$0|$1|$KEPT|$(cat)\" >&2; exit 7";
    let mut child = Command::new(env!("CARGO_BIN_EXE_shikumi-witness"))
        .args(["/bin/sh", "-c", script, "named", "an argument"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("KEPT", "a value")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"its input").unwrap();
    let ran = child.wait_with_output().unwrap();
    let said = String::from_utf8(ran.stderr).unwrap();
    let (first, rest) = said.split_once('\n').unwrap();
    let line: serde_json::Value = serde_json::from_str(first).unwrap();
    assert_eq!(line["schema"], shikumi_witness::SCHEMA);
    // no test runs as a sandbox's first process.
    assert_eq!(line["sandboxed"], false);
    assert_eq!(rest, "named|an argument|a value|its input\n");
    assert_eq!(ran.status.code(), Some(7));
}

#[test]
fn a_program_that_cannot_run_fails_the_build_and_is_named() {
    let ran = Command::new(env!("CARGO_BIN_EXE_shikumi-witness"))
        .arg("/nowhere/program")
        .output()
        .unwrap();
    assert!(!ran.status.success());
    let said = String::from_utf8(ran.stderr).unwrap();
    assert!(said.contains("running /nowhere/program: "), "{said}");
}
