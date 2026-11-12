//! the errexit check: under `set -e`, no shell function is called where bash ignores `set -e`.
//! bash ignores it in everything a condition runs: the list after `if`, `elif`, `while` or `until`,
//! a pipeline after `!`, and every pipeline of a `&&` or `||` list but the last. that holds through
//! every function, subshell and group such a command runs, so a function called there goes on past
//! its first failing command, and a step written to stop at it doesn't. the fix is to call it on
//! its own, or as a background job (`step &`) whose `wait` is tested, since a background job keeps
//! `set -e`; the `wait` isn't a function, so the rule passes it.
//!
//! a call is a command whose name is a function the shell knows: one the script defines, one a
//! tracked script it sources through a Nix path literal defines, such as
//! `source ${./tests/repository.sh}`, and, when it sources a path it doesn't name, such as
//! `source "$helpers"`, one any library defines. a library is a tracked script some shell sources
//! through a Nix path literal. a command whose name is built from a variable counts when its
//! literal start begins a known function's name, as `"step_$step"` does. a command substitution
//! is opaque to that rule: bash drops `set -e` in every one, condition or not, unless the shell
//! runs `shopt -s inherit_errexit`. so a second rule has every script that turns `set -e` on turn
//! that on too: a shell script, and each of a Nix file's indented strings that runs its own `set`,
//! such as a `writeShellScript` body. a builder phase that doesn't needs nothing, since stdenv's
//! setup turns both on (nixpkgs 26.11, `pkgs/stdenv/generic/setup.sh` line 13), and a library runs
//! under its sourcer's options. the NixOS test driver runs each machine command after a
//! `set -euo pipefail;` of its own and no shopt, text this check never sees, so a command
//! substitution in a machine command still drops `set -e`.
//!
//! a `.nix` file is read whole, for the reason [`crate::shell`] gives, and so is a library, which
//! runs under its sourcer's options; another `.sh` or `.bash` file is read once it turns `set -e`
//! on. each of a Nix file's indented strings is shell, with the indentation Nix takes off taken
//! off and each interpolation a word, and its functions are those any of its strings knows, since
//! one string is often spliced into another.
//!
//! the shell is lexed and parsed here only as far as lists, pipelines and compound commands go;
//! words stay opaque, quotes and expansions included. that's written here rather than taken from a
//! crate. brush-parser 0.4.0 (MIT, the brush shell's own) parses all of bash, and brings bon,
//! cached, insta, peg, thiserror and tracing with it. rnix 0.15.1 (MIT, the NixOS organization's,
//! on rowan) would parse a whole Nix file to reach the indented strings, where this needs only
//! their escapes and interpolations. either would bring a parsing framework to a lint over a
//! handful of scripts.

use std::collections::BTreeSet;

use crate::{Finding, Position};

/// the tracked scripts some shell sources by a path literal, and every function they define.
/// a library runs under the options of whatever sources it, so it's read under `set -e` whatever
/// it says; and a script that sources a path it doesn't name may be sourcing any of them, so it
/// knows all their functions.
#[derive(Debug, Default)]
pub(crate) struct Libraries {
    paths: BTreeSet<String>,
    functions: BTreeSet<String>,
}

impl Libraries {
    /// the libraries `shell`, every tracked file that holds shell with its contents, source. `read`
    /// gives a tracked file's contents by its path from the repository's root.
    pub(crate) fn find<'a>(
        shell: impl IntoIterator<Item = (&'a str, Vec<u8>)>,
        read: &dyn Fn(&str) -> Option<Vec<u8>>,
    ) -> Self {
        let mut libraries = Self::default();
        for (path, contents) in shell {
            for script in scripts_in(path, &contents) {
                for source in sources(&lex(&script.text)) {
                    if let Source::Literal(sourced) = source {
                        libraries.paths.insert(sourced);
                    }
                }
            }
        }
        for path in &libraries.paths {
            if let Some(text) = read(path) {
                defined(&lex(&text), &mut libraries.functions);
            }
        }
        libraries
    }
}

/// the shell `contents` holds as `path` says: every indented string of a Nix file, or a shell
/// script whole.
fn scripts_in(path: &str, contents: &[u8]) -> Vec<Script> {
    if path.ends_with(".nix") {
        nix_strings(path, contents)
    } else {
        vec![Script {
            text: contents.to_vec(),
            at: (0..contents.len()).collect(),
        }]
    }
}

/// every call of a function in `contents` where bash ignores `set -e`, at its name. `read` gives
/// the contents of a tracked file by its path from the repository's root, for a script that's
/// sourced, and `libraries` what [`Libraries::find`] found over every tracked file.
pub(crate) fn check(
    path: &str,
    contents: &[u8],
    read: &dyn Fn(&str) -> Option<Vec<u8>>,
    libraries: &Libraries,
) -> Vec<Finding> {
    let under_errexit =
        path.ends_with(".nix") || errexit(contents) || libraries.paths.contains(path);
    if !under_errexit {
        return Vec::new();
    }
    let scripts = scripts_in(path, contents);
    let lexed: Vec<Vec<Token>> = scripts.iter().map(|script| lex(&script.text)).collect();
    let mut functions = BTreeSet::new();
    for tokens in &lexed {
        defined(tokens, &mut functions);
        for source in sources(tokens) {
            match source {
                Source::Literal(sourced) => {
                    if let Some(text) = read(&sourced) {
                        defined(&lex(&text), &mut functions);
                    }
                }
                Source::Named => functions.extend(libraries.functions.iter().cloned()),
            }
        }
    }
    let mut findings = Vec::new();
    for (script, tokens) in scripts.iter().zip(&lexed) {
        let mut parser = Parser {
            tokens,
            at: 0,
            functions: &functions,
            ignored: Vec::new(),
        };
        // a word that ends a list where none was open is passed over, so the rest is still read.
        while parser.at < tokens.len() {
            let calls = parser.list();
            parser.report(calls);
            parser.at += 1;
        }
        for call in parser.ignored {
            let offset = script.at.get(call.at).copied().unwrap_or(0);
            findings.push(Finding::at(
                path,
                Position::of(contents, offset),
                format!(
                    "the function `{}` runs as a condition or before `&&` or `||`, where bash \
                     ignores `set -e` in everything it runs, so it goes on past a failing \
                     command; call it on its own, or as a background job whose `wait` is tested",
                    call.name
                ),
            ));
        }
    }
    findings.sort_by_key(|finding| finding.position());
    findings
}

/// every script in `contents` that turns `set -e` on without `shopt -s inherit_errexit`, at its
/// `set`.
pub(crate) fn inherited(path: &str, contents: &[u8]) -> Vec<Finding> {
    let mut findings = Vec::new();
    for script in &scripts_in(path, contents) {
        if let Some(at) = errexit_at(&script.text)
            && !inherits(&script.text)
        {
            let offset = script.at.get(at).copied().unwrap_or(0);
            findings.push(Finding::at(
                path,
                Position::of(contents, offset),
                "this script turns `set -e` on without `shopt -s inherit_errexit`, so bash drops \
                 `set -e` inside every command substitution and a failing command there goes on; \
                 turn it on beside the `set`",
            ));
        }
    }
    findings
}

/// whether a script turns `set -e` on, by a `set` with an `e` in a flag cluster or
/// `set -o errexit`.
fn errexit(contents: &[u8]) -> bool {
    errexit_at(contents).is_some()
}

/// where a script first turns `set -e` on: the start of that `set`'s line.
fn errexit_at(contents: &[u8]) -> Option<usize> {
    lines(contents).find_map(|(at, line)| {
        let mut words = line.split_whitespace();
        if words.next() != Some("set") {
            return None;
        }
        let mut words = words.peekable();
        while let Some(word) = words.next() {
            if word == "-o" && words.peek() == Some(&"errexit") {
                return Some(at);
            }
            if let Some(flags) = word.strip_prefix('-')
                && !flags.starts_with('-')
                && flags.contains('e')
            {
                return Some(at);
            }
        }
        None
    })
}

/// whether a script runs `shopt -s inherit_errexit`, which keeps `set -e` in its command
/// substitutions.
fn inherits(contents: &[u8]) -> bool {
    lines(contents).any(|(_, line)| {
        let mut words = line.split_whitespace();
        words.next() == Some("shopt")
            && words.next() == Some("-s")
            && words.any(|word| word == "inherit_errexit")
    })
}

/// each line of `contents` with where it starts.
fn lines(contents: &[u8]) -> impl Iterator<Item = (usize, String)> + '_ {
    let mut at = 0;
    contents
        .split_inclusive(|&byte| byte == b'\n')
        .map(move |line| {
            let start = at;
            at += line.len();
            (start, String::from_utf8_lossy(line).into_owned())
        })
}

/// shell text and, for each byte of it, the byte of the file it came from.
struct Script {
    text: Vec<u8>,
    at: Vec<usize>,
}

/// what an interpolation of a path literal becomes in a Nix string's shell: this, then the path
/// from the repository's root.
const NIX_PATH: &str = "__nix_path__";

/// every indented string of a Nix file as shell: each interpolation becomes one word, a path
/// literal's naming the tracked file it is. strings in interpolations are found too.
fn nix_strings(path: &str, contents: &[u8]) -> Vec<Script> {
    let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
    let mut scripts = Vec::new();
    nix_code(contents, 0, directory, &mut scripts, false);
    scripts
}

/// reads Nix code from `from` until its end or, `inside` an interpolation, its closing brace, and
/// returns where it stopped; every indented string found goes to `scripts`.
fn nix_code(
    bytes: &[u8],
    from: usize,
    directory: &str,
    scripts: &mut Vec<Script>,
    inside: bool,
) -> usize {
    let mut at = from;
    let mut depth = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b'#' => {
                at = bytes[at..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(bytes.len(), |end| at + end);
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                at = bytes[at + 2..]
                    .windows(2)
                    .position(|pair| pair == b"*/")
                    .map_or(bytes.len(), |end| at + 2 + end + 2);
            }
            b'"' => at = nix_quoted(bytes, at + 1, directory, scripts),
            b'\'' if bytes.get(at + 1) == Some(&b'\'') => {
                at = nix_indented(bytes, at + 2, directory, scripts);
            }
            b'{' => {
                depth += 1;
                at += 1;
            }
            b'}' => {
                if inside && depth == 0 {
                    return at + 1;
                }
                depth = depth.saturating_sub(1);
                at += 1;
            }
            _ => at += 1,
        }
    }
    at
}

/// skips a double-quoted Nix string from just inside its opening quote, reading its
/// interpolations as code.
fn nix_quoted(bytes: &[u8], from: usize, directory: &str, scripts: &mut Vec<Script>) -> usize {
    let mut at = from;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'"' => return at + 1,
            b'$' if bytes.get(at + 1) == Some(&b'{') => {
                at = nix_code(bytes, at + 2, directory, scripts, true);
            }
            _ => at += 1,
        }
    }
    at
}

/// reads an indented string from just inside its opening quotes into a script, and returns where
/// it ends.
fn nix_indented(bytes: &[u8], from: usize, directory: &str, scripts: &mut Vec<Script>) -> usize {
    let mut script = Script {
        text: Vec::new(),
        at: Vec::new(),
    };
    let mut at = from;
    while at < bytes.len() {
        if bytes[at..].starts_with(b"''") {
            match bytes.get(at + 2) {
                Some(b'\'') => {
                    script.push(b"''", at);
                    at += 3;
                }
                Some(b'$') => {
                    script.push(b"$", at);
                    at += 3;
                }
                Some(b'\\') => {
                    script.push(&bytes[at + 3..(at + 4).min(bytes.len())], at);
                    at += 4;
                }
                _ => {
                    at += 2;
                    break;
                }
            }
        } else if bytes[at..].starts_with(b"${") {
            let end = nix_code(bytes, at + 2, directory, scripts, true);
            let inner = String::from_utf8_lossy(&bytes[at + 2..end.saturating_sub(1)]);
            let inner = inner.trim();
            let word = if inner.starts_with("./") || inner.starts_with("../") {
                format!("{NIX_PATH}{}", joined(directory, inner))
            } else {
                "__nix__".to_owned()
            };
            script.push(word.as_bytes(), at);
            at = end;
        } else {
            script.push(&bytes[at..=at], at);
            at += 1;
        }
    }
    scripts.push(script.dedented());
    at
}

impl Script {
    /// the script as Nix gives it: a first line of nothing but whitespace dropped, and the spaces
    /// every line that holds more than whitespace starts with taken off every line.
    fn dedented(self) -> Self {
        let mut lines: Vec<(usize, usize)> = Vec::new();
        let mut start = 0;
        for (at, &byte) in self.text.iter().enumerate() {
            if byte == b'\n' {
                lines.push((start, at + 1));
                start = at + 1;
            }
        }
        lines.push((start, self.text.len()));
        let blank = |&(from, to): &(usize, usize)| {
            self.text[from..to]
                .iter()
                .all(|byte| byte.is_ascii_whitespace())
        };
        if lines
            .first()
            .is_some_and(|line| blank(line) && line.1 > line.0)
        {
            lines.remove(0);
        }
        let indentation = lines
            .iter()
            .filter(|line| !blank(line))
            .map(|&(from, to)| {
                self.text[from..to]
                    .iter()
                    .take_while(|&&b| b == b' ')
                    .count()
            })
            .min()
            .unwrap_or(0);
        let mut dedented = Self {
            text: Vec::with_capacity(self.text.len()),
            at: Vec::with_capacity(self.at.len()),
        };
        for (from, to) in lines {
            let spaces = self.text[from..to]
                .iter()
                .take(indentation)
                .take_while(|&&b| b == b' ')
                .count();
            dedented
                .text
                .extend_from_slice(&self.text[from + spaces..to]);
            dedented.at.extend_from_slice(&self.at[from + spaces..to]);
        }
        dedented
    }

    fn push(&mut self, text: &[u8], from: usize) {
        self.text.extend_from_slice(text);
        self.at.extend(std::iter::repeat_n(from, text.len()));
    }
}

/// `relative`, a path literal, joined to `directory`, both from the repository's root.
fn joined(directory: &str, relative: &str) -> String {
    let mut parts: Vec<&str> = directory
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    for part in relative.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Word(String),
    Op(Op),
    /// a redirection, whose target is the next word.
    Redirect,
}

/// a control operator, a newline, which ends a command as `;` does, or a parenthesis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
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
struct Token {
    kind: Kind,
    at: usize,
}

/// the control operators as they're written, longest first, so each is matched whole; a newline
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
/// whole, so nothing inside them is an operator. it never fails: text that doesn't close runs to
/// the end.
fn lex(text: &[u8]) -> Vec<Token> {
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
            at = line_end(text, at);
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

/// whether `name` can name a shell function.
fn function_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// adds every function `tokens` define: `name () { … }` or `( … )`, or `function name`.
fn defined(tokens: &[Token], functions: &mut BTreeSet<String>) {
    for (at, token) in tokens.iter().enumerate() {
        let Kind::Word(name) = &token.kind else {
            continue;
        };
        if Reserved::of(name) == Some(Reserved::Function)
            && let Some(Token {
                kind: Kind::Word(named),
                ..
            }) = tokens.get(at + 1)
            && function_name(named)
        {
            functions.insert(named.clone());
            continue;
        }
        let parens = matches!(
            (
                tokens.get(at + 1).map(|token| &token.kind),
                tokens.get(at + 2).map(|token| &token.kind)
            ),
            (Some(Kind::Op(Op::Open)), Some(Kind::Op(Op::Close)))
        );
        if !parens || !function_name(name) {
            continue;
        }
        let body = tokens[at + 3..]
            .iter()
            .find(|token| token.kind != Kind::Op(Op::Newline))
            .map(|token| &token.kind);
        let starts_body = match body {
            Some(Kind::Op(op)) => *op == Op::Open,
            Some(Kind::Word(word)) => Reserved::of(word) == Some(Reserved::OpenBrace),
            _ => false,
        };
        if starts_body {
            functions.insert(name.clone());
        }
    }
}

/// what a `source` sources.
enum Source {
    /// a tracked file, through a Nix path literal.
    Literal(String),
    /// whatever a word that isn't one names, such as a variable.
    Named,
}

/// what `tokens` source, by the `source` and `.` commands' first argument.
fn sources(tokens: &[Token]) -> Vec<Source> {
    tokens
        .windows(2)
        .filter_map(|pair| match (&pair[0].kind, &pair[1].kind) {
            (Kind::Word(command), Kind::Word(path)) if command == "source" || command == "." => {
                Some(match path.strip_prefix(NIX_PATH) {
                    Some(sourced) => Source::Literal(sourced.to_owned()),
                    None => Source::Named,
                })
            }
            _ => None,
        })
        .collect()
}

/// a call of a function, by where its name starts, and whether bash ignores `set -e` where it is.
#[derive(Debug)]
struct Call {
    at: usize,
    name: String,
    ignored: bool,
}

/// reads lists, pipelines and compound commands, gathering the calls each holds, so a list that
/// turns out to stand before `&&` or `||`, or in a condition, can mark everything in it.
struct Parser<'a> {
    tokens: &'a [Token],
    at: usize,
    functions: &'a BTreeSet<String>,
    /// calls found where bash ignores `set -e`.
    ignored: Vec<Call>,
}

/// a word bash reads as part of a compound command's syntax where it stands as a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reserved {
    If,
    Then,
    Elif,
    Else,
    Fi,
    While,
    Until,
    For,
    Select,
    Do,
    Done,
    Case,
    In,
    Esac,
    Function,
    Bang,
    Time,
    OpenBrace,
    CloseBrace,
}

/// the reserved words as they're written.
const RESERVED: [(&str, Reserved); 19] = [
    ("if", Reserved::If),
    ("then", Reserved::Then),
    ("elif", Reserved::Elif),
    ("else", Reserved::Else),
    ("fi", Reserved::Fi),
    ("while", Reserved::While),
    ("until", Reserved::Until),
    ("for", Reserved::For),
    ("select", Reserved::Select),
    ("do", Reserved::Do),
    ("done", Reserved::Done),
    ("case", Reserved::Case),
    ("in", Reserved::In),
    ("esac", Reserved::Esac),
    ("function", Reserved::Function),
    ("!", Reserved::Bang),
    ("time", Reserved::Time),
    ("{", Reserved::OpenBrace),
    ("}", Reserved::CloseBrace),
];

impl Reserved {
    fn of(word: &str) -> Option<Self> {
        RESERVED
            .iter()
            .find(|(written, _)| *written == word)
            .map(|(_, reserved)| *reserved)
    }

    /// whether it ends the list before it, standing where a command would.
    fn ends_list(self) -> bool {
        match self {
            Self::Then
            | Self::Elif
            | Self::Else
            | Self::Fi
            | Self::Do
            | Self::Done
            | Self::Esac
            | Self::CloseBrace => true,
            Self::If
            | Self::While
            | Self::Until
            | Self::For
            | Self::Select
            | Self::Case
            | Self::In
            | Self::Function
            | Self::Bang
            | Self::Time
            | Self::OpenBrace => false,
        }
    }
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Kind> {
        self.tokens.get(self.at).map(|token| &token.kind)
    }

    fn peek_op(&self) -> Option<Op> {
        match self.peek() {
            Some(Kind::Op(op)) => Some(*op),
            _ => None,
        }
    }

    /// the reserved word the next token is, if it is one.
    fn reserved(&self) -> Option<Reserved> {
        match self.peek() {
            Some(Kind::Word(word)) => Reserved::of(word),
            _ => None,
        }
    }

    fn skip_newlines(&mut self) {
        while self.peek_op() == Some(Op::Newline) {
            self.at += 1;
        }
    }

    /// keeps the calls bash ignores `set -e` in; a call outside a condition says nothing.
    fn report(&mut self, calls: Vec<Call>) {
        self.ignored
            .extend(calls.into_iter().filter(|call| call.ignored));
    }

    /// a list of and-or lists, up to a reserved word that ends one, a closing `)`, a case item's
    /// end, or the end.
    fn list(&mut self) -> Vec<Call> {
        let mut calls = Vec::new();
        loop {
            match self.peek() {
                None => break,
                Some(Kind::Op(Op::Newline | Op::Semicolon | Op::Background)) => self.at += 1,
                Some(Kind::Op(Op::Close | Op::CaseEnd)) => break,
                Some(_) if self.reserved().is_some_and(Reserved::ends_list) => break,
                Some(_) => {
                    let before = self.at;
                    calls.extend(self.and_or());
                    if self.at == before {
                        self.at += 1;
                    }
                }
            }
        }
        calls
    }

    /// pipelines joined by `&&` and `||`: bash ignores `set -e` in all but the last.
    fn and_or(&mut self) -> Vec<Call> {
        let mut calls = self.pipeline();
        while matches!(self.peek_op(), Some(Op::And | Op::Or)) {
            for call in &mut calls {
                call.ignored = true;
            }
            self.at += 1;
            self.skip_newlines();
            calls.extend(self.pipeline());
        }
        calls
    }

    fn pipeline(&mut self) -> Vec<Call> {
        let mut negated = false;
        while let Some(prefix @ (Reserved::Bang | Reserved::Time)) = self.reserved() {
            negated |= prefix == Reserved::Bang;
            self.at += 1;
        }
        let mut calls = self.command();
        while matches!(self.peek_op(), Some(Op::Pipe | Op::PipeBoth)) {
            self.at += 1;
            self.skip_newlines();
            calls.extend(self.command());
        }
        if negated {
            for call in &mut calls {
                call.ignored = true;
            }
        }
        calls
    }

    /// a condition's list, everything in it ignored.
    fn condition(&mut self) -> Vec<Call> {
        let mut calls = self.list();
        for call in &mut calls {
            call.ignored = true;
        }
        calls
    }

    /// steps past `reserved` if it's next.
    fn expect(&mut self, reserved: Reserved) {
        if self.reserved() == Some(reserved) {
            self.at += 1;
        }
    }

    /// steps up to `reserved`, past whatever stands before it.
    fn skip_to(&mut self, reserved: Reserved) {
        while self.peek().is_some() && self.reserved() != Some(reserved) {
            self.at += 1;
        }
    }

    fn command(&mut self) -> Vec<Call> {
        let calls = if self.peek_op() == Some(Op::Open) {
            self.at += 1;
            let calls = self.list();
            if self.peek_op() == Some(Op::Close) {
                self.at += 1;
            }
            calls
        } else {
            match self.reserved() {
                Some(Reserved::OpenBrace) => {
                    self.at += 1;
                    let calls = self.list();
                    self.expect(Reserved::CloseBrace);
                    calls
                }
                Some(Reserved::If) => self.if_clause(),
                Some(Reserved::While | Reserved::Until) => {
                    self.at += 1;
                    let mut calls = self.condition();
                    self.expect(Reserved::Do);
                    calls.extend(self.list());
                    self.expect(Reserved::Done);
                    calls
                }
                Some(Reserved::For | Reserved::Select) => {
                    self.skip_to(Reserved::Do);
                    self.expect(Reserved::Do);
                    let calls = self.list();
                    self.expect(Reserved::Done);
                    calls
                }
                Some(Reserved::Case) => self.case_clause(),
                Some(Reserved::Function) => {
                    self.at += 2;
                    if self.peek_op() == Some(Op::Open) {
                        self.at += 2;
                    }
                    self.definition();
                    Vec::new()
                }
                // a word that only ends a list, or follows one, reads as a command's name here.
                Some(
                    Reserved::Then
                    | Reserved::Elif
                    | Reserved::Else
                    | Reserved::Fi
                    | Reserved::Do
                    | Reserved::Done
                    | Reserved::In
                    | Reserved::Esac
                    | Reserved::Bang
                    | Reserved::Time
                    | Reserved::CloseBrace,
                )
                | None => {
                    if matches!(self.peek(), Some(Kind::Word(_) | Kind::Redirect)) {
                        self.simple()
                    } else {
                        Vec::new()
                    }
                }
            }
        };
        self.redirections();
        calls
    }

    /// a function's body: what it calls is judged where the body stands, never where the function
    /// is called, so it's reported now.
    fn definition(&mut self) {
        self.skip_newlines();
        let calls = self.command();
        self.report(calls);
    }

    fn redirections(&mut self) {
        while self.peek() == Some(&Kind::Redirect) {
            self.at += 1;
            if matches!(self.peek(), Some(Kind::Word(_))) {
                self.at += 1;
            }
        }
    }

    fn if_clause(&mut self) -> Vec<Call> {
        self.at += 1;
        let mut calls = self.condition();
        self.expect(Reserved::Then);
        calls.extend(self.list());
        loop {
            match self.reserved() {
                Some(Reserved::Elif) => {
                    self.at += 1;
                    calls.extend(self.condition());
                    self.expect(Reserved::Then);
                    calls.extend(self.list());
                }
                Some(Reserved::Else) => {
                    self.at += 1;
                    calls.extend(self.list());
                }
                _ => {
                    self.expect(Reserved::Fi);
                    return calls;
                }
            }
        }
    }

    fn case_clause(&mut self) -> Vec<Call> {
        self.skip_to(Reserved::In);
        self.expect(Reserved::In);
        let mut calls = Vec::new();
        loop {
            self.skip_newlines();
            if self.peek().is_none() {
                return calls;
            }
            if self.reserved() == Some(Reserved::Esac) {
                self.at += 1;
                return calls;
            }
            // the pattern, up to its `)`.
            if self.peek_op() == Some(Op::Open) {
                self.at += 1;
            }
            while self.peek().is_some() && self.peek_op() != Some(Op::Close) {
                self.at += 1;
            }
            self.at += 1;
            calls.extend(self.list());
            if self.peek_op() == Some(Op::CaseEnd) {
                self.at += 1;
            }
        }
    }

    /// a simple command, or a function's definition: assignments, then its name and arguments.
    fn simple(&mut self) -> Vec<Call> {
        let mut calls = Vec::new();
        let mut named = false;
        while let Some(token) = self.tokens.get(self.at) {
            match &token.kind {
                Kind::Redirect => self.redirections(),
                Kind::Word(word) if !named && assignment(word) => self.at += 1,
                Kind::Word(word) if !named => {
                    named = true;
                    self.at += 1;
                    if self.peek_op() == Some(Op::Open)
                        && self.tokens.get(self.at + 1).map(|t| &t.kind)
                            == Some(&Kind::Op(Op::Close))
                    {
                        self.at += 2;
                        self.definition();
                        return calls;
                    }
                    if self.calls_function(word) {
                        calls.push(Call {
                            at: token.at,
                            name: word.clone(),
                            ignored: false,
                        });
                    }
                }
                Kind::Word(_) => self.at += 1,
                Kind::Op(_) => break,
            }
        }
        calls
    }

    /// whether a command named `word` runs a defined function: by its name, or, built from a
    /// variable, by a literal start that begins one's name.
    fn calls_function(&self, word: &str) -> bool {
        let unquoted: String = word.chars().filter(|&c| c != '"' && c != '\'').collect();
        match unquoted.find('$') {
            None => self.functions.contains(&unquoted),
            Some(0) => false,
            Some(dollar) => {
                let start = &unquoted[..dollar];
                self.functions.iter().any(|name| name.starts_with(start))
            }
        }
    }
}

/// whether a word before a command's name is an assignment, `name=value` or `name+=value`.
fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        !name.is_empty() && function_name(name) && !name.contains('-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(path: &str, source: &str) -> Vec<(usize, usize)> {
        found_with(path, source, &|_| None)
    }

    fn found_with(
        path: &str,
        source: &str,
        read: &dyn Fn(&str) -> Option<Vec<u8>>,
    ) -> Vec<(usize, usize)> {
        let libraries = Libraries::find([(path, source.as_bytes().to_vec())], read);
        check(path, source.as_bytes(), read, &libraries)
            .into_iter()
            .map(|finding| {
                let position = finding.position().unwrap();
                (position.line, position.column)
            })
            .collect()
    }

    // the shape that lost a check's failures: a step function called before `||`, and a subshell
    // running steps before `||`, each found at the step's name, as is every other place bash
    // ignores `set -e`: after `if`, `elif`, `while`, `until` and `!`, and before `&&`.
    #[test]
    fn a_function_where_set_e_is_ignored_is_found() {
        let script = "#!/usr/bin/env bash\n\
                      set -euo pipefail\n\
                      step_one() { false; echo past; }\n\
                      run_step() {\n  local status=0\n\
                      \x20 (\n    \"step_$1\"\n  ) > log 2>&1 || status=$?\n\
                      \x20 return \"$status\"\n}\n\
                      run_step one || failed=1\n\
                      if step_one; then :; elif ! step_one; then :; fi\n\
                      while step_one; do :; done\n\
                      until step_one; do :; done\n\
                      step_one && echo ok\n\
                      ! step_one\n";
        assert_eq!(
            found("check.sh", script),
            [
                (7, 5),
                (11, 1),
                (12, 4),
                (12, 29),
                (13, 7),
                (14, 7),
                (15, 1),
                (16, 3),
            ]
        );
    }

    // the fixed shape passes: each step a background job of a runner that's only ever started as
    // one, with only the waits tested. so does a function called alone, after the last `||`, in a
    // pipeline, with its input redirected, in a then-branch or in a command substitution, a
    // condition made of commands that aren't functions, and a function's name inside quotes, a
    // `[[ ]]`, a comment or a heredoc.
    #[test]
    fn the_fixed_shape_and_calls_outside_conditions_pass() {
        let script = "set -e\n\
                      step_one() { false; }\n\
                      run_step() {\n  local status=0\n\
                      \x20 ( \"step_$1\" ) > log 2>&1 &\n  wait \"$!\" || status=$?\n\
                      \x20 return \"$status\"\n}\n\
                      start_step() {\n  run_step \"$1\" &\n  started=$!\n}\n\
                      start_step one\n\
                      wait \"$started\" || failed=1\n\
                      step_one\n\
                      false || step_one\n\
                      step_one | tee out\n\
                      step_one < input > output\n\
                      if [ -f a ]; then step_one; fi\n\
                      x=$(step_one) || true\n\
                      echo 'step_one || x' \"step_one && y\"\n\
                      [[ -n step_one && -f step_one ]] || true\n\
                      # step_one || x\n\
                      cat <<EOF || true\nstep_one\nEOF\n\
                      case $x in\n  a|b) step_one ;;\n  *) step_one ;;\nesac\n";
        assert_eq!(found("check.sh", script), []);
    }

    // a script that never turns `set -e` on has nothing for bash to ignore.
    #[test]
    fn only_scripts_under_set_e_and_nix_are_read() {
        let script = "f() { false; }\nf || true\n";
        assert_eq!(found("check.sh", script), []);
        assert_eq!(
            found("check.sh", &format!("set -o errexit\n{script}")),
            [(3, 1)]
        );
        assert_eq!(found("check.sh", &format!("set -eu\n{script}")), [(3, 1)]);
    }

    // a Nix file's indented strings are its shell, and one string's function is called in another,
    // as one string is spliced into the next; so is a function a string sources by a path literal.
    // what's in a double-quoted Nix string or outside every string is no shell.
    #[test]
    fn a_nix_file_s_strings_are_shell_with_their_sourced_functions() {
        let nix = "{ pkgs }:\nlet\n  prelude = ''\n    git() { command git \"$@\"; }\n  '';\n\
                   in\n{\n  a = pkgs.runCommand \"a\" { } ''\n    ${prelude}\n\
                   \x20   source ${./tests/repository.sh}\n\
                   \x20   if git merge; then exit 1; fi\n\
                   \x20   repository a || true\n\
                   \x20   echo ''${x}\n  '';\n  b = \"git() { :; }\";\n}\n";
        let read = |path: &str| {
            (path == "nix/tests/repository.sh").then(|| b"repository() { :; }\n".to_vec())
        };
        assert_eq!(found_with("nix/x.nix", nix, &read), [(11, 8), (12, 5)]);
    }

    /// what the rule finds in `path`, among `files`, a repository's tracked shell by path.
    fn found_in(files: &[(&str, &str)], path: &str) -> Vec<(usize, usize)> {
        let read = |wanted: &str| {
            files
                .iter()
                .find(|(tracked, _)| *tracked == wanted)
                .map(|(_, text)| text.as_bytes().to_vec())
        };
        let shell = files
            .iter()
            .map(|(tracked, text)| (*tracked, text.as_bytes().to_vec()));
        let libraries = Libraries::find(shell, &read);
        let contents = read(path).unwrap();
        check(path, &contents, &read, &libraries)
            .into_iter()
            .map(|finding| {
                let position = finding.position().unwrap();
                (position.line, position.column)
            })
            .collect()
    }

    // an arithmetic command is one word, its closing parentheses included, so a condition or a
    // group around one still ends where it should and what follows it is still read.
    #[test]
    fn an_arithmetic_command_ends_where_its_parentheses_close() {
        let script = "set -e\n\
                      step_one() { false; }\n\
                      if (( n > 3 )) || step_one; then :; fi\n\
                      while (( n-- )) && step_one; do :; done\n\
                      { (( i++ )); step_one; } || true\n";
        assert_eq!(found("check.sh", script), [(3, 19), (4, 20), (5, 14)]);
    }

    // a library, a script some shell sources by a path literal, runs under its sourcer's `set -e`
    // though it never turns it on, and a script that sources a path held in a variable may be
    // sourcing any library, so it knows every library's functions; a Nix string that sources one
    // by its literal knows its functions too.
    #[test]
    fn a_library_s_functions_are_known_wherever_it_may_be_sourced() {
        let library = "library_step() { false; }\n\
                       library_outer() {\n  library_step || true\n}\n";
        let checks = "{ pkgs }:\n{\n  merge = pkgs.runCommand \"merge\" { } ''\n\
                      \x20   source ${./tests/library.sh}\n\
                      \x20   if library_step . merge; then exit 1; fi\n  '';\n}\n";
        let run = "set -euo pipefail\nhelpers=$1\nsource \"$helpers\"\n\
                   library_step || true\nif library_step; then :; fi\n";
        let files = [
            ("nix/tests/library.sh", library),
            ("nix/checks.nix", checks),
            ("nix/run.sh", run),
        ];
        assert_eq!(found_in(&files, "nix/tests/library.sh"), [(3, 3)]);
        assert_eq!(found_in(&files, "nix/checks.nix"), [(5, 8)]);
        assert_eq!(found_in(&files, "nix/run.sh"), [(4, 1), (5, 4)]);
        assert_eq!(
            found_in(&[("nix/tests/library.sh", library)], "nix/tests/library.sh"),
            []
        );
    }

    // Nix takes an indented string's common indentation off before the shell sees it, so a
    // heredoc's delimiter written at the string's indentation ends the heredoc, and what follows
    // is read.
    #[test]
    fn a_heredoc_in_a_nix_string_ends_at_its_delimiter() {
        let nix = "{ pkgs }:\npkgs.runCommand \"x\" { } ''\n\
                   \x20 step() { false; }\n\
                   \x20 cat <<EOF > $out\n\
                   \x20 text\n\
                   \x20 EOF\n\
                   \x20 step || true\n''\n";
        assert_eq!(found("x.nix", nix), [(7, 3)]);
    }

    fn inherit_findings(path: &str, source: &str) -> Vec<(usize, usize)> {
        inherited(path, source.as_bytes())
            .into_iter()
            .map(|finding| {
                let position = finding.position().unwrap();
                (position.line, position.column)
            })
            .collect()
    }

    // a script that turns `set -e` on, by any spelling, without `inherit_errexit` is found at its
    // `set`, and so is each indented string of a Nix file that runs its own, such as a
    // `writeShellScript` body; the shopt in one string doesn't cover another.
    #[test]
    fn set_e_without_inherit_errexit_is_found() {
        assert_eq!(
            inherit_findings(
                "a.sh",
                "#!/usr/bin/env bash\nset -euo pipefail\nx=$(false)\n"
            ),
            [(2, 1)]
        );
        assert_eq!(inherit_findings("a.sh", "set -o errexit\n"), [(1, 1)]);
        assert_eq!(
            inherit_findings(
                "a.sh",
                "set -e\nshopt -s nullglob\n# shopt -s inherit_errexit\n"
            ),
            [(1, 1)]
        );
        let nix = "{\n  a = writeShellScript \"a\" ''\n    set -euo pipefail\n    \
                   shopt -s inherit_errexit\n  '';\n  b = writeShellScript \"b\" ''\n    \
                   set -eu\n  '';\n}\n";
        assert_eq!(inherit_findings("x.nix", nix), [(7, 5)]);
    }

    // a script that turns both on passes, whichever comes first and with other options beside
    // the shopt, as does one that never turns `set -e` on, a library it sources, and a builder
    // phase, which runs no `set` of its own since stdenv's setup turns both on.
    #[test]
    fn set_e_with_inherit_errexit_or_none_at_all_passes() {
        assert_eq!(
            inherit_findings("a.sh", "set -euo pipefail\nshopt -s inherit_errexit\n"),
            []
        );
        assert_eq!(
            inherit_findings("a.sh", "shopt -s nullglob inherit_errexit\nset -e\n"),
            []
        );
        assert_eq!(inherit_findings("lib.sh", "step() { x=$(false); }\n"), []);
        assert_eq!(
            inherit_findings("x.nix", "{ buildPhase = ''\n  x=$(false)\n''; }\n"),
            []
        );
    }
}
