//! which tracked files hold shell, and the lexer the checks that read shell share.
//!
//! every shell fragment a Nix file holds runs under `set -e` and pipefail. stdenv's setup turns
//! both on for every builder phase, and the NixOS test driver runs `set -euo pipefail` before each
//! command a machine runs (nixpkgs 26.11, `pkgs/stdenv/generic/setup.sh` lines 4-5 and
//! `nixos/lib/test-driver/src/test_driver/machine/__init__.py` line 1191). so a check reads a
//! `.nix` file's shell whatever it says, and a shell script only once it turns on the option the
//! check is about.

use std::ops::Range;

pub(crate) fn applies(path: &str) -> bool {
    path.ends_with(".nix") || path.ends_with(".sh") || path.ends_with(".bash")
}

/// shell text and, for each byte of it, the byte of the file it came from.
#[derive(Debug)]
pub(crate) struct Script {
    pub(crate) text: Vec<u8>,
    pub(crate) at: Vec<usize>,
}

impl Script {
    /// the bytes of the file `range` of the script came from.
    pub(crate) fn in_file(&self, range: &Range<usize>) -> Range<usize> {
        let start = self.at.get(range.start).copied().unwrap_or(0);
        let end = range
            .end
            .checked_sub(1)
            .and_then(|last| self.at.get(last))
            .map_or(start, |&last| last + 1);
        start..end.max(start)
    }
}

/// the shell `contents` holds as `path` says. that's every indented string of a Nix file, or a
/// shell script whole.
pub(crate) fn scripts_in(path: &str, contents: &[u8]) -> Vec<Script> {
    if path.ends_with(".nix") {
        crate::nix::read(path, contents).scripts
    } else {
        vec![Script {
            text: contents.to_vec(),
            at: (0..contents.len()).collect(),
        }]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Word(String),
    Op(Op),
    /// a redirection, whose target is the next word.
    Redirect,
}

/// a control operator, a newline, which ends a command as `;` does, or a parenthesis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    And,
    Or,
    Pipe,
    /// `|&`, a pipe that takes stderr too.
    PipeBoth,
    Semicolon,
    Background,
    Newline,
    /// `;;`, `;&` and `;;&`, which end a `case` item.
    CaseEnd,
    Open,
    Close,
}

#[derive(Debug, Clone)]
pub(crate) struct Token {
    pub(crate) kind: Kind,
    pub(crate) at: usize,
}

/// the control operators as they're written, longest first, so each is matched whole. a newline
/// and the parentheses are read on their own.
const OPS: [(&str, Op); 9] = [
    (";;&", Op::CaseEnd),
    ("&&", Op::And),
    ("||", Op::Or),
    (";;", Op::CaseEnd),
    (";&", Op::CaseEnd),
    ("|&", Op::PipeBoth),
    (";", Op::Semicolon),
    ("&", Op::Background),
    ("|", Op::Pipe),
];

/// the redirection operators, longest first.
const REDIRECTS: [&str; 12] = [
    "&>>", "<<<", "<<-", "&>", ">>", ">&", "<&", "<>", ">|", "<<", ">", "<",
];

/// splits shell text into words, operators and redirections. a heredoc's body and a comment are
/// skipped, a `[[ … ]]` or `(( … ))` is one word, and a word's quotes and expansions are read
/// whole, so nothing inside them is an operator. it never fails, and text that doesn't close runs
/// to the end.
pub(crate) fn lex(text: &[u8]) -> Vec<Token> {
    scan(text, &mut Vec::new())
}

/// every comment of shell text, by the bytes it covers, a script's `#!` line included.
pub(crate) fn comments(text: &[u8]) -> Vec<Range<usize>> {
    let mut comments = Vec::new();
    scan(text, &mut comments);
    comments
}

/// [`lex`], with each comment it skips put in `comments`.
fn scan(text: &[u8], comments: &mut Vec<Range<usize>>) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut heredocs: Vec<(Vec<u8>, bool)> = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let byte = text[at];
        if byte == b'\\' && text.get(at + 1) == Some(&b'\n') {
            at += 2;
            continue;
        }
        if byte == b' ' || byte == b'\t' || byte == b'\r' {
            at += 1;
            continue;
        }
        if byte == b'#' {
            let end = line_end(text, at);
            comments.push(at..end);
            at = end;
            continue;
        }
        if byte == b'\n' {
            tokens.push(Token {
                kind: Kind::Op(Op::Newline),
                at,
            });
            at += 1;
            for (delimiter, tabs) in heredocs.drain(..) {
                at = heredoc_end(text, at, &delimiter, tabs);
            }
            continue;
        }
        if text[at..].starts_with(b"((") {
            let end = balanced(text, at, b'(', b')');
            tokens.push(word(text, at, end));
            at = end;
            continue;
        }
        if byte == b'(' || byte == b')' {
            tokens.push(Token {
                kind: Kind::Op(if byte == b'(' { Op::Open } else { Op::Close }),
                at,
            });
            at += 1;
            continue;
        }
        if let Some(redirect) = REDIRECTS
            .iter()
            .find(|redirect| text[at..].starts_with(redirect.as_bytes()))
        {
            at += redirect.len();
            // a heredoc's delimiter is read here, so it's no word of the command.
            if matches!(*redirect, "<<" | "<<-") {
                let (delimiter, end) = heredoc_word(text, at);
                heredocs.push((delimiter, *redirect == "<<-"));
                at = end;
            } else {
                tokens.push(Token {
                    kind: Kind::Redirect,
                    at,
                });
            }
            continue;
        }
        if let Some((written, op)) = OPS
            .iter()
            .find(|(written, _)| text[at..].starts_with(written.as_bytes()))
        {
            tokens.push(Token {
                kind: Kind::Op(*op),
                at,
            });
            at += written.len();
            continue;
        }
        // every byte that starts no operator starts a word, so a word is never empty.
        let end = word_end(text, at).max(at + 1);
        // a word of digits right before a redirection is its descriptor.
        if text[at..end].iter().all(u8::is_ascii_digit)
            && matches!(text.get(end), Some(b'<' | b'>'))
        {
            at = end;
            continue;
        }
        if &text[at..end] == b"[[" {
            let close = find_word(text, end, b"]]").unwrap_or(text.len());
            tokens.push(word(text, at, close));
            at = close;
            continue;
        }
        tokens.push(word(text, at, end));
        at = end;
    }
    tokens
}

fn word(text: &[u8], from: usize, to: usize) -> Token {
    Token {
        kind: Kind::Word(String::from_utf8_lossy(&text[from..to]).into_owned()),
        at: from,
    }
}

fn line_end(text: &[u8], from: usize) -> usize {
    text[from..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(text.len(), |end| from + end)
}

/// where the word starting at `from` ends, past its quotes and expansions.
fn word_end(text: &[u8], from: usize) -> usize {
    let mut at = from;
    while at < text.len() {
        match text[at] {
            b' ' | b'\t' | b'\r' | b'\n' | b'|' | b'&' | b';' | b'(' | b')' | b'<' | b'>' => {
                break;
            }
            b'\\' => at += 2,
            b'\'' => {
                at = text[at + 1..]
                    .iter()
                    .position(|&byte| byte == b'\'')
                    .map_or(text.len(), |end| at + 1 + end + 1);
            }
            b'"' => at = quoted_end(text, at + 1),
            b'`' => {
                at = text[at + 1..]
                    .iter()
                    .position(|&byte| byte == b'`')
                    .map_or(text.len(), |end| at + 1 + end + 1);
            }
            b'$' if text.get(at + 1) == Some(&b'(') => at = balanced(text, at + 1, b'(', b')'),
            b'$' if text.get(at + 1) == Some(&b'{') => at = balanced(text, at + 1, b'{', b'}'),
            _ => at += 1,
        }
    }
    at.min(text.len())
}

/// where a double-quoted string ends, from just inside its quote.
fn quoted_end(text: &[u8], from: usize) -> usize {
    let mut at = from;
    while at < text.len() {
        match text[at] {
            b'\\' => at += 2,
            b'"' => return at + 1,
            b'$' if text.get(at + 1) == Some(&b'(') => at = balanced(text, at + 1, b'(', b')'),
            b'$' if text.get(at + 1) == Some(&b'{') => at = balanced(text, at + 1, b'{', b'}'),
            b'`' => {
                at = text[at + 1..]
                    .iter()
                    .position(|&byte| byte == b'`')
                    .map_or(text.len(), |end| at + 1 + end + 1);
            }
            _ => at += 1,
        }
    }
    text.len()
}

/// where the bracket opening at `from` closes, past the quotes inside it.
fn balanced(text: &[u8], from: usize, open: u8, close: u8) -> usize {
    let mut depth = 0usize;
    let mut at = from;
    while at < text.len() {
        let byte = text[at];
        if byte == open {
            depth += 1;
        } else if byte == close {
            depth -= 1;
            if depth == 0 {
                return at + 1;
            }
        } else if byte == b'\\' {
            at += 1;
        } else if byte == b'\'' && open == b'(' {
            at = text[at + 1..]
                .iter()
                .position(|&b| b == b'\'')
                .map_or(text.len(), |end| at + 1 + end);
        } else if byte == b'"' {
            at = quoted_end(text, at + 1).saturating_sub(1);
        }
        at += 1;
    }
    text.len()
}

/// where the word `wanted` next stands alone from `from`, by its end.
fn find_word(text: &[u8], from: usize, wanted: &[u8]) -> Option<usize> {
    let mut at = from;
    while at < text.len() {
        if text[at].is_ascii_whitespace() {
            at += 1;
            continue;
        }
        let end = word_end(text, at).max(at + 1);
        if &text[at..end] == wanted {
            return Some(end);
        }
        at = end;
    }
    None
}

/// a heredoc's delimiter, unquoted, and where its word ends.
fn heredoc_word(text: &[u8], from: usize) -> (Vec<u8>, usize) {
    let mut at = from;
    while matches!(text.get(at), Some(b' ' | b'\t')) {
        at += 1;
    }
    let end = word_end(text, at);
    let delimiter = text[at..end]
        .iter()
        .copied()
        .filter(|&byte| !matches!(byte, b'\'' | b'"' | b'\\'))
        .collect();
    (delimiter, end)
}

/// where the heredoc whose body starts at `from` ends, past its delimiter's line.
fn heredoc_end(text: &[u8], from: usize, delimiter: &[u8], tabs: bool) -> usize {
    let mut at = from;
    while at < text.len() {
        let end = line_end(text, at);
        let mut line = &text[at..end];
        if tabs {
            while let [b'\t', rest @ ..] = line {
                line = rest;
            }
        }
        at = (end + 1).min(text.len());
        if line == delimiter {
            break;
        }
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix_files_and_shell_scripts_hold_shell() {
        assert!(applies("nix/x.nix") && applies("a.sh") && applies("b.bash"));
        assert!(!applies("crates/a/src/lib.rs") && !applies("docs/a.md"));
    }
}
