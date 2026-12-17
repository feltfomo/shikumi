//! the early-reader check. under pipefail no pipe ends in a reader that stops before its input
//! does. such a reader, `grep -q` at its first match or `head` at its last line, closes the pipe
//! while the command writing into it may still be writing. that command dies of SIGPIPE, which
//! pipefail makes the pipeline's failure, so a check whose answer was yes fails, or not, by timing.
//! the fix is a reader that reads to the end, such as `grep … > /dev/null` or `sed -n '1,20p'`, or
//! one that reads its files itself.

use crate::shell::{self, Kind, Op};
use crate::{Finding, Position};

/// the readers that stop early whatever their flags.
const ALWAYS_EARLY: [&str; 2] = ["head", "read"];

/// grep's flags that make it stop before its input ends. it stops at the first match, at a count
/// of them, or at the first matching or non-matching file.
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

/// every pipe in `contents` that ends in an early reader, at its `|`. a `.nix` file's indented
/// strings are read whatever they say, and a shell script once it turns pipefail on, for the
/// reason [`crate::shell`] gives.
///
/// a pipe is what [`crate::shell::lex`] reads as one, so a `|` in a comment, inside single quotes
/// or doubled into `||` is none. a double-quoted word is read again as a command line of its own,
/// since a command a NixOS test runs, or one `bash -c` is given, is written in one. the command
/// after a pipe is read by its first word and its flags. a reader the pipe reaches through a
/// function, a group or `xargs` isn't seen.
pub(crate) fn check(path: &str, contents: &[u8]) -> Vec<Finding> {
    if !path.ends_with(".nix") && !contents.windows(8).any(|window| window == b"pipefail") {
        return Vec::new();
    }
    let mut findings = Vec::new();
    for script in shell::scripts_in(path, contents) {
        let mut found = Vec::new();
        pipes_in(&script.text, 0, 1, &mut found);
        for (at, reader) in found {
            let offset = script.at.get(at).copied().unwrap_or(0);
            findings.push(Finding::at(
                path,
                Position::of(contents, offset),
                format!(
                    "a pipe ends in `{reader}`, which stops reading before its input ends; under pipefail the command writing into it can die of SIGPIPE and fail the pipeline, so read a file or end the pipe in a reader that reads to the end"
                ),
            ));
        }
    }
    findings.sort_by_key(Finding::position);
    findings
}

/// each pipe in `text` that ends in an early reader, by where its `|` is plus `base`, with the
/// reader. a double-quoted word is read again, `depth` more times.
fn pipes_in(text: &[u8], base: usize, depth: usize, found: &mut Vec<(usize, String)>) {
    let tokens = shell::lex(text);
    for (index, token) in tokens.iter().enumerate() {
        match &token.kind {
            Kind::Op(Op::Pipe | Op::PipeBoth) => {
                // a pipe may end its line, and its command start on the next.
                let words: Vec<&str> = tokens[index + 1..]
                    .iter()
                    .skip_while(|next| matches!(next.kind, Kind::Op(Op::Newline)))
                    .map_while(|next| match &next.kind {
                        Kind::Word(word) => Some(word.as_str()),
                        _ => None,
                    })
                    .collect();
                if let Some(reader) = early_reader(&words) {
                    found.push((base + token.at, reader));
                }
            }
            Kind::Word(word) if depth > 0 => {
                if let Some(inner) = word.strip_prefix('"').and_then(|w| w.strip_suffix('"')) {
                    pipes_in(inner.as_bytes(), base + token.at + 1, depth - 1, found);
                }
            }
            _ => {}
        }
    }
}

/// the reader `words`, a command's, is, when it stops early.
fn early_reader(words: &[&str]) -> Option<String> {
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
        if *word == "--" || !word.starts_with('-') {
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

    // every way the tree has written an early reader behind a pipe is found at its `|`. that's a
    // pipe continued onto the next line, one at a line's end, each of grep's flags that stop
    // early, alone or in a cluster, and a command a NixOS test runs inside a Python string.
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

    // a script that never turns pipefail on loses nothing to an early reader. a Nix file's shell
    // always runs under it.
    #[test]
    fn only_shell_under_pipefail_and_nix_are_read() {
        assert_eq!(found("check.sh", "producer | grep -q done\n"), []);
        assert_eq!(found("x.nix", "''\n  producer | head -1\n''\n"), [(2, 12)]);
    }

    // a `#` inside quotes starts no comment, so a pipe after it is read.
    #[test]
    fn a_pipe_after_a_quoted_hash_is_read() {
        let script = "set -euo pipefail\necho \"a #b\" | head -1\n";
        assert_eq!(found("check.sh", script), [(2, 13)]);
    }
}
