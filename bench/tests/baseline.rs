//! the baseline command's own refusals, run as a person runs it, from a directory of its own.

use std::process::Command;

// Cargo reads the config of every directory above the one it builds in, so a work directory given
// from below a config that sets rustflags is refused as its absolute path is, and nothing is built.
#[test]
fn a_relative_work_directory_below_a_config_with_rustflags_is_refused() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join(".cargo")).unwrap();
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        "[build]\nrustflags = [\"-g\"]\n",
    )
    .unwrap();
    let below = root.path().join("below");
    std::fs::create_dir_all(below.join("work")).unwrap();
    let ran = Command::new(env!("CARGO_BIN_EXE_shikumi-bench"))
        .current_dir(&below)
        .args(["cargo-baseline", "--seed", "1", "--crates", "3"])
        .args(["--depth", "2", "--dependencies-per-crate", "1"])
        .args(["--work-dir", "work", "--out", "records.jsonl"])
        .args(["--machine", "planted", "--repetition", "0"])
        .args(["--commit", "0000000000000000000000000000000000000000"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(
        !ran.status.success() && said.contains(".cargo/config.toml sets build.rustflags"),
        "the baseline ran below a config that sets rustflags, {}: {said}",
        ran.status
    );
    assert_eq!(
        std::fs::read(below.join("records.jsonl")).unwrap(),
        b"",
        "a refused baseline wrote a record"
    );
}
