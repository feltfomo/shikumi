//! the early-reader check: under pipefail no pipe ends in a reader that stops before its input
//! does. such a reader, `grep -q` at its first match or `head` at its last line, closes the pipe
//! while the command writing into it may still be writing, and that command dies of SIGPIPE, which
//! pipefail makes the pipeline's failure: a check whose answer was yes fails, or not, by timing.
//! the fix is a reader that reads to the end, such as `grep … > /dev/null` or `sed -n '1,20p'`, or
//! one that reads its files itself.
//!
//! every shell fragment a Nix file holds runs under pipefail: stdenv's setup sets it for every
//! builder phase, and the NixOS test driver sets `set -euo pipefail` before each command a machine
//! runs (nixpkgs 26.11, `pkgs/stdenv/generic/setup.sh` line 5 and
//! `nixos/lib/test-driver/src/test_driver/machine/__init__.py` line 1191). so a `.nix` file is read
//! whole, and a shell script when it turns pipefail on.
//!
//! shell isn't parsed here. a pipe is a `|` that isn't `||`, `|&`'s first half aside, or Nix's `|>`,
//! outside a comment, and the command after it, past spaces and line continuations, is read by its
//! first word and its flags. that finds the shape as it's written in a pipeline. a reader the pipe
//! reaches through a function, a group or `xargs` isn't seen, and a `|` that isn't a pipe, such as
//! one in a regex or a `case` pattern, is read as one when one of the readers follows it.

use crate::{Finding, Position};

/// the readers that stop early whatever their flags.
const ALWAYS_EARLY: [&str; 2] = ["head", "read"];

/// grep's flags that make it stop before its input ends: at the first match, at a count of them,
/// or at the first matching or non-matching file.
const GREP_EARLY_LONG: [&str; 5] = [
    "--quiet",
    "--silent",
    "--max-count",
    "--files-with-matches",
    "--files-without-match",
];
const GREP_EARLY_SHORT: &[u8] = b"qmlL";
/// grep's short flags that take the rest of their cluster, or the next word, as a value.
const GREP_VALUED_SHORT: &[u8] = b"efABCD";

pub(crate) fn applies(path: &str) -> bool {
    path.ends_with(".nix") || path.ends_with(".sh") || path.ends_with(".bash")
}

/// every pipe in `contents` that ends in an early reader, at its `|`.
pub(crate) fn check(path: &str, contents: &[u8]) -> Vec<Finding> {
    let text = String::from_utf8_lossy(contents);
    if !path.ends_with(".nix") && !text.contains("pipefail") {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut findings = Vec::new();
    let mut in_comment = false;
    for (at, &byte) in bytes.iter().enumerate() {
        match byte {
            b'\n' => in_comment = false,
            b'#' if !in_comment && (at == 0 || bytes[at - 1].is_ascii_whitespace()) => {
                in_comment = true;
            }
            b'|' if !in_comment && is_pipe(bytes, at) => {
                if let Some(reader) = early_reader(bytes, at + 1) {
                    findings.push(Finding::at(
                        path,
                        Position::of(bytes, at),
                        format!(
                            "a pipe ends in `{reader}`, which stops reading before its input ends; under pipefail the command writing into it can die of SIGPIPE and fail the pipeline, so read a file or end the pipe in a reader that reads to the end"
                        ),
                    ));
                }
            }
            _ => {}
        }
    }
    findings
}

fn is_pipe(bytes: &[u8], at: usize) -> bool {
    let before = at.checked_sub(1).map(|before| bytes[before]);
    let after = bytes.get(at + 1).copied();
    before != Some(b'|') && !matches!(after, Some(b'|' | b'>'))
}

/// the reader the command starting at `from` is, when it stops early.
fn early_reader(bytes: &[u8], from: usize) -> Option<String> {
    let words = command_words(bytes, from);
    let first = words.first()?;
    let name = first.rsplit('/').next().unwrap_or(first);
    if ALWAYS_EARLY.contains(&name) {
        return Some(name.to_owned());
    }
    if !matches!(name, "grep" | "egrep" | "fgrep") {
        return None;
    }
    let mut flags = words[1..].iter();
    while let Some(word) = flags.next() {
        if word == "--" || !word.starts_with('-') {
            break;
        }
        if let Some(long) = word.strip_prefix("--") {
            let long = long.split('=').next().unwrap_or(long);
            if GREP_EARLY_LONG.contains(&format!("--{long}").as_str()) {
                return Some(format!("grep {word}"));
            }
            continue;
        }
        for &flag in &word.as_bytes()[1..] {
            if GREP_EARLY_SHORT.contains(&flag) {
                return Some(format!("grep {word}"));
            }
            if GREP_VALUED_SHORT.contains(&flag) {
                // a flag with nothing after it in its cluster takes the next word as its value.
                if word.as_bytes().last() == Some(&flag) {
                    flags.next();
                }
                break;
            }
        }
    }
    None
}

/// the words of the command starting at `from`, up to the end of the command: a pipe, a list
/// operator, a redirection, a closing bracket or quote, or a line end that isn't continued.
fn command_words(bytes: &[u8], from: usize) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = Vec::new();
    let mut at = from;
    let mut started = false;
    while at < bytes.len() {
        let byte = bytes[at];
        if byte == b'\\' && bytes.get(at + 1) == Some(&b'\n') {
            at += 2;
            continue;
        }
        let ends = matches!(byte, b'|' | b';' | b'&' | b'>' | b'<' | b')' | b'"' | b'`')
            || (byte == b'\n' && started);
        if ends {
            break;
        }
        if byte.is_ascii_whitespace() {
            if !word.is_empty() {
                words.push(String::from_utf8_lossy(&word).into_owned());
                word.clear();
            }
        } else {
            started = true;
            word.push(byte);
        }
        at += 1;
    }
    if !word.is_empty() {
        words.push(String::from_utf8_lossy(&word).into_owned());
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(path: &str, source: &str) -> Vec<(usize, usize)> {
        check(path, source.as_bytes())
            .into_iter()
            .map(|finding| {
                let position = finding.position().unwrap();
                (position.line, position.column)
            })
            .collect()
    }

    // every way the tree has written an early reader behind a pipe is found at its `|`: a pipe
    // continued onto the next line, one at a line's end, each of grep's flags that stop early,
    // alone or in a cluster, and a command a NixOS test runs inside a Python string.
    #[test]
    fn a_planted_early_reader_is_found() {
        let script = "set -euo pipefail\n\
                      cat a b \\\n  | grep -qF -f reached && ok=1\n\
                      grep '^error' x | grep -Fq -- \"$named\" || exit 1\n\
                      diff a b | head -20\n\
                      producer |\n  grep --quiet done\n\
                      producer | grep -c -m1 done\n\
                      producer | grep --max-count=1 done\n\
                      producer | read first\n\
                      producer | /usr/bin/grep -l done\n";
        assert_eq!(
            found("check.sh", script),
            [
                (3, 3),
                (4, 17),
                (5, 10),
                (6, 10),
                (8, 10),
                (9, 10),
                (10, 10),
                (11, 10)
            ]
        );
        let nix = "{ ... }: {\n  testScript = ''\n    machine.succeed(\"journalctl | grep -q started\")\n  '';\n}\n";
        assert_eq!(found("test.nix", nix), [(3, 33)]);
    }

    // readers that read to the end, readers that read their own files, flags whose value only
    // looks like an early one, and a `|` that isn't a pipe all pass.
    #[test]
    fn a_reader_that_reads_to_the_end_or_no_pipe_at_all_passes() {
        let script = "set -euo pipefail\n\
                      grep '^error' x | grep -F -- \"$named\" > /dev/null\n\
                      grep -qF -f reached a b\n\
                      diff a b > d || sed -n '1,20p' d\n\
                      producer | grep -e -q done\n\
                      producer | grep -- -q\n\
                      producer | while read -r line; do :; done\n\
                      producer | tail -n 1\n\
                      test -f a || head -1 a\n\
                      # producer | grep -q done\n\
                      echo ok # producer | head\n";
        assert_eq!(found("check.sh", script), []);
        assert_eq!(found("a.nix", "{ x }: x |> head\n"), []);
    }

    // a script that never turns pipefail on loses nothing to an early reader; a Nix file's shell
    // always runs under it.
    #[test]
    fn only_shell_under_pipefail_and_nix_are_read() {
        assert_eq!(found("check.sh", "producer | grep -q done\n"), []);
        assert!(applies("nix/x.nix") && applies("a.sh") && applies("b.bash"));
        assert!(!applies("crates/a/src/lib.rs") && !applies("docs/a.md"));
        assert_eq!(found("x.nix", "''\n  producer | head -1\n''\n"), [(2, 12)]);
    }
}
