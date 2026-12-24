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

// a unit that lists a source sees its entries in name order, at the source's own path, whatever
// order the disk gives, and can't write there. the source itself is as it was afterwards. a source
// that can't be shown so is named in the line, and the unit runs on it as it is.
#[cfg(target_os = "linux")]
#[test]
fn a_source_is_shown_as_its_sorted_copy_to_the_unit_alone() {
    let source = tempfile::tempdir().unwrap();
    for name in ["z", "b", "y", "a", "x"] {
        std::fs::write(source.path().join(name), name).unwrap();
    }
    let missing = source.path().join("missing");
    let script = "ls -U \"$1\"; echo more 2>/dev/null > \"$1/late\" || echo refused";
    let ran = Command::new(env!("CARGO_BIN_EXE_shikumi-witness"))
        .arg(shikumi_witness::SORTED)
        .arg(source.path())
        .arg(shikumi_witness::SORTED)
        .arg(&missing)
        .args(["/bin/sh", "-c", script, "unit"])
        .arg(source.path())
        .output()
        .unwrap();
    let said = String::from_utf8(ran.stderr).unwrap();
    let line: serde_json::Value = serde_json::from_str(said.lines().next().unwrap()).unwrap();
    assert_eq!(
        line["as_found"],
        serde_json::json!([{ "at": missing, "why": "refused" }]),
        "{said}"
    );
    assert_eq!(
        String::from_utf8(ran.stdout).unwrap(),
        "a\nb\nx\ny\nz\nrefused\n"
    );
    assert_eq!(std::fs::read_dir(source.path()).unwrap().count(), 5);
}

// where a namespace can be made and not finished, the unit runs in the ones its builder was started
// in, on the source as it is.
#[cfg(target_os = "linux")]
#[test]
fn a_namespace_that_cannot_be_finished_leaves_the_unit_where_it_was() {
    shikumi_testing::passes_with_memory(
        "a_namespace_that_cannot_be_finished_leaves_the_unit_where_it_was_inside",
        1 << 20,
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run in a namespace of its own by a_namespace_that_cannot_be_finished_leaves_the_unit_where_it_was"]
fn a_namespace_that_cannot_be_finished_leaves_the_unit_where_it_was_inside() {
    shikumi_testing::in_memory_of_its_own();
    shikumi_testing::read_only_proc().unwrap();
    let source = tempfile::tempdir_in(shikumi_testing::MEMORY).unwrap();
    let namespaces = ["/proc/self/ns/user", "/proc/self/ns/mnt"];
    let ran = Command::new(env!("CARGO_BIN_EXE_shikumi-witness"))
        .arg(shikumi_witness::SORTED)
        .arg(source.path())
        .arg("readlink")
        .args(namespaces)
        .output()
        .unwrap();
    let said = String::from_utf8(ran.stderr).unwrap();
    assert!(ran.status.success(), "{said}");
    let started_in = namespaces.map(|at| std::fs::read_link(at).unwrap().display().to_string());
    assert_eq!(
        String::from_utf8(ran.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        started_in
    );
    let line: serde_json::Value = serde_json::from_str(said.lines().next().unwrap()).unwrap();
    assert_eq!(
        line["as_found"],
        serde_json::json!([{ "at": source.path(), "why": "refused" }]),
        "{said}"
    );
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
