//! the comments of a tracked Rust, Nix, shell or TOML file, by the bytes they cover, for the checks
//! that read comments and for the count `repo-check comment-lines` prints.

use std::ops::Range;

use crate::{nix, rust, shell};

shikumi_closed::closed_set! {
    pub(crate) enum Language (name: &'static str, extensions: &'static [&'static str]) {
        Rust => { name: "rust", extensions: &["rs"] },
        Nix => { name: "nix", extensions: &["nix"] },
        Shell => { name: "shell", extensions: &["sh", "bash"] },
        Toml => { name: "toml", extensions: &["toml"] },
    }
}

impl Language {
    pub(crate) fn of(path: &str) -> Option<Self> {
        let extension = path.rsplit_once('.')?.1;
        Self::ALL
            .iter()
            .copied()
            .find(|language| language.extensions().contains(&extension))
    }
}

pub(crate) fn applies(path: &str) -> bool {
    Language::of(path).is_some()
}

/// the marker a line comment starts with, longest first, or none for a block comment.
pub(crate) fn line_marker(raw: &str) -> Option<&'static str> {
    ["//!", "///", "//", "#"]
        .into_iter()
        .find(|marker| raw.starts_with(marker))
}

/// what a block comment opens with, longest first, or none for a line comment.
pub(crate) fn block_opener(raw: &str) -> Option<&'static str> {
    ["/**", "/*!", "/*"]
        .into_iter()
        .find(|opener| raw.starts_with(opener))
}

/// every comment of `contents`, in order. a Nix file's comments include those of the shell in its
/// indented strings, since that shell is code the file holds. a script's `#!` line isn't one.
pub(crate) fn comments(language: Language, path: &str, contents: &[u8]) -> Vec<Range<usize>> {
    let mut found = match language {
        Language::Rust => rust::comments(contents),
        Language::Toml => toml(contents),
        Language::Shell => shell::comments(contents)
            .into_iter()
            .filter(|comment| !(comment.start == 0 && contents.starts_with(b"#!")))
            .collect(),
        Language::Nix => {
            let read = nix::read(path, contents);
            let mut found = read.comments;
            for script in &read.scripts {
                found.extend(
                    shell::comments(&script.text)
                        .iter()
                        .map(|comment| script.in_file(comment)),
                );
            }
            found
        }
    };
    found.sort_by_key(|comment| (comment.start, comment.end));
    found
}

/// a file's lines, those that hold a comment, and those of its header: the comment lines it opens
/// with, after a `#!` line, up to the first line that holds code or nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Count {
    pub(crate) lines: usize,
    pub(crate) comment: usize,
    pub(crate) header: usize,
}

pub(crate) fn count(language: Language, path: &str, contents: &[u8]) -> Count {
    let comments = comments(language, path, contents);
    let mut in_comment = vec![false; contents.len()];
    for comment in &comments {
        in_comment[comment.clone()].fill(true);
    }
    let mut count = Count::default();
    let mut header_open = true;
    let mut start = 0;
    for line in contents.split_inclusive(|&byte| byte == b'\n') {
        let range = start..start + line.len();
        start = range.end;
        count.lines += 1;
        let holds_comment = in_comment[range.clone()].contains(&true);
        let holds_code = range
            .clone()
            .any(|at| !in_comment[at] && !contents[at].is_ascii_whitespace());
        if holds_comment {
            count.comment += 1;
        }
        let shebang = count.lines == 1 && line.starts_with(b"#!");
        if shebang {
            continue;
        }
        if header_open && holds_comment && !holds_code {
            count.header += 1;
        } else {
            header_open = false;
        }
    }
    count
}

/// TOML's comments: a `#` outside a string to the end of its line.
fn toml(contents: &[u8]) -> Vec<Range<usize>> {
    let mut comments = Vec::new();
    let mut at = 0;
    while at < contents.len() {
        at = match contents[at] {
            b'#' => {
                let end = contents[at..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(contents.len(), |end| at + end);
                comments.push(at..end);
                end
            }
            quote @ (b'"' | b'\'') => toml_string_end(contents, at, quote),
            _ => at + 1,
        };
    }
    comments
}

/// past the TOML string that opens with `quote` at `from`: a basic string, which takes escapes,
/// or a literal one, which doesn't, on one line or, opened by three quotes, on many.
fn toml_string_end(contents: &[u8], from: usize, quote: u8) -> usize {
    let triple = [quote; 3];
    let multiline = contents[from..].starts_with(&triple);
    let mut at = from + if multiline { 3 } else { 1 };
    while at < contents.len() {
        match contents[at] {
            b'\\' if quote == b'"' => at += 2,
            b'\n' if !multiline => return at,
            byte if byte == quote => {
                if !multiline {
                    return at + 1;
                }
                if contents[at..].starts_with(&triple) {
                    // a multiline string may end in up to two quotes of its own before the three.
                    let quotes = contents[at..]
                        .iter()
                        .take_while(|&&byte| byte == quote)
                        .count();
                    return at + quotes.min(5);
                }
                at += 1;
            }
            _ => at += 1,
        }
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(path: &str, source: &str) -> Vec<String> {
        let language = Language::of(path).unwrap();
        comments(language, path, source.as_bytes())
            .into_iter()
            .map(|comment| source[comment].to_owned())
            .collect()
    }

    #[test]
    fn rust_comments_are_line_doc_and_block_comments_outside_literals() {
        let source = "//! header\n/// doc\nfn a() { \"// not\"; } // trailing\n/* block */\n";
        assert_eq!(
            texts("a.rs", source),
            ["//! header", "/// doc", "// trailing", "/* block */"]
        );
    }

    // a Nix file holds its own comments and those of the shell in its indented strings, each where
    // it is in the file. a `#` inside a string is neither.
    #[test]
    fn nix_comments_include_the_shell_ones_in_its_strings() {
        let source = "# top\n{\n  a = \"# not\"; /* b */\n  c = ''\n    # shell\n    echo '#' # end\n  '';\n}\n";
        assert_eq!(
            texts("a.nix", source),
            ["# top", "/* b */", "# shell", "# end"]
        );
    }

    #[test]
    fn a_scripts_shebang_and_quoted_hashes_are_no_comments() {
        let source = "#!/usr/bin/env bash\n# one\necho \"# no\" '# no' a#b # two\n";
        assert_eq!(texts("a.sh", source), ["# one", "# two"]);
    }

    #[test]
    fn toml_comments_are_outside_every_kind_of_string() {
        let source =
            "# one\na = \"#\" # two\nb = '#'\nc = \"\"\"\n# no\n\"\"\"\nd = '''#'''# three\n";
        assert_eq!(texts("a.toml", source), ["# one", "# two", "# three"]);
    }

    // the header stops at the first line that holds code or nothing, and a `#!` line is no part
    // of it. a comment after code counts as a comment line, not a header line.
    #[test]
    fn a_count_holds_every_comment_line_and_the_header() {
        let source = "#!/bin/sh\n# a\n# b\n\n# c\necho x # d\n";
        assert_eq!(
            count(Language::Shell, "a.sh", source.as_bytes()),
            Count {
                lines: 6,
                comment: 4,
                header: 2
            }
        );
    }
}
