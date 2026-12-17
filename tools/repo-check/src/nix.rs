//! a Nix file's comments and its indented strings, read as far as the checks need: strings,
//! interpolations and comments, never the expressions between them. rnix 0.15.1 would parse the
//! whole file to reach them. this needs only their escapes and interpolations.

use std::ops::Range;

use crate::shell::Script;

/// what an interpolation of a path literal becomes in a Nix string's shell: this, then the path
/// from the repository's root.
pub(crate) const NIX_PATH: &str = "__nix_path__";

/// what a read of a Nix file finds: its indented strings as shell, and its own comments by the
/// bytes they cover.
#[derive(Debug, Default)]
pub(crate) struct Found {
    pub(crate) scripts: Vec<Script>,
    pub(crate) comments: Vec<Range<usize>>,
}

/// every indented string and comment of the Nix file at `path`. an interpolation in a string
/// becomes one word, a path literal's naming the tracked file it is, and strings in
/// interpolations are found too.
pub(crate) fn read(path: &str, contents: &[u8]) -> Found {
    let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
    let mut found = Found::default();
    nix_code(contents, 0, directory, &mut found, false);
    found
}

/// reads Nix code from `from` until its end or, `inside` an interpolation, its closing brace, and
/// returns where it stopped.
fn nix_code(bytes: &[u8], from: usize, directory: &str, found: &mut Found, inside: bool) -> usize {
    let mut at = from;
    let mut depth = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b'#' => {
                let end = bytes[at..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(bytes.len(), |end| at + end);
                found.comments.push(at..end);
                at = end;
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                let end = bytes[at + 2..]
                    .windows(2)
                    .position(|pair| pair == b"*/")
                    .map_or(bytes.len(), |end| at + 2 + end + 2);
                found.comments.push(at..end);
                at = end;
            }
            b'"' => at = nix_quoted(bytes, at + 1, directory, found),
            b'\'' if bytes.get(at + 1) == Some(&b'\'') => {
                at = nix_indented(bytes, at + 2, directory, found);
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
fn nix_quoted(bytes: &[u8], from: usize, directory: &str, found: &mut Found) -> usize {
    let mut at = from;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'"' => return at + 1,
            b'$' if bytes.get(at + 1) == Some(&b'{') => {
                at = nix_code(bytes, at + 2, directory, found, true);
            }
            _ => at += 1,
        }
    }
    at
}

/// reads an indented string from just inside its opening quotes into a script, and returns where
/// it ends.
fn nix_indented(bytes: &[u8], from: usize, directory: &str, found: &mut Found) -> usize {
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
            let end = nix_code(bytes, at + 2, directory, found, true);
            let inner = String::from_utf8_lossy(&bytes[at + 2..end.saturating_sub(1)]);
            let inner = inner.trim();
            let word = if inner.starts_with("./") || inner.starts_with("../") {
                format!(
                    "{NIX_PATH}{}",
                    crate::normalized(&format!("{directory}/{inner}"))
                )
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
    found.scripts.push(script.dedented());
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
