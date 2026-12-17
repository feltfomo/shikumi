//! the comments check: no sentence of a comment starts with a capital letter its word doesn't need,
//! and no comment is a divider, as the writing guide's code comments section has it. a word needs
//! its capital when it's an acronym, an identifier, a marker such as `TODO:`, or a name. a name is
//! a word the tree's comments write capitalized in the middle of a sentence at least as often as
//! they write it in lowercase, so the names come from the tree rather than from a list kept here.
//!
//! a comment is read as prose: inline code, a fenced block in a doc comment, a doc comment's
//! heading and a table row are passed over. lines of one kind of line comment in a row are one
//! comment, so a sentence goes on across them.

use std::collections::HashMap;

use crate::comments::{self, Language};
use crate::{Finding, Position};

/// words that end in a full stop without ending a sentence.
const ABBREVIATIONS: &[&str] = &["e.g.", "i.e.", "etc.", "vs.", "cf."];

/// how often a word is written capitalized in the middle of a sentence, and how often in
/// lowercase, by the word in lowercase.
type Counts = HashMap<String, (usize, usize)>;

/// what one file's comments say: each sentence's first word that starts with a capital, how the
/// file writes each word, where a semicolon chains two clauses, and its dividers.
#[derive(Debug, Default)]
pub(crate) struct Scan {
    starts: Vec<(usize, String)>,
    counts: Counts,
    semicolons: Vec<usize>,
    dividers: Vec<usize>,
}

/// the words the tree's comments treat as names, from every file's [`Scan`].
#[derive(Debug, Default)]
pub(crate) struct Names(Counts);

impl Names {
    /// every file's counts, merged on the data-parallel pool.
    pub(crate) fn of(scans: &[Scan]) -> Self {
        use shikumi_parallel::rayon::prelude::*;
        let merged = scans
            .par_iter()
            .fold(Counts::new, |mut merged, scan| {
                merge(&mut merged, &scan.counts);
                merged
            })
            .reduce(Counts::new, |mut merged, other| {
                merge(&mut merged, &other);
                merged
            });
        Self(merged)
    }

    /// a word the tree writes capitalized mid-sentence at least as often as in lowercase, or never
    /// writes in lowercase at all.
    fn is_name(&self, word: &str) -> bool {
        let (capitalized, lowercase) = self.0.get(&word.to_lowercase()).copied().unwrap_or((0, 0));
        lowercase == 0 || (capitalized > 0 && capitalized >= lowercase)
    }
}

fn merge(into: &mut Counts, from: &Counts) {
    for (word, (capitalized, lowercase)) in from {
        let counts = into.entry(word.clone()).or_default();
        counts.0 += capitalized;
        counts.1 += lowercase;
    }
}

pub(crate) fn scan(path: &str, contents: &[u8]) -> Scan {
    let mut scan = Scan::default();
    let (Some(language), Ok(text)) = (Language::of(path), std::str::from_utf8(contents)) else {
        return scan;
    };
    for block in blocks(language, path, text) {
        scan.read(text, &block);
    }
    scan
}

/// the findings `scan` holds once `names` says which capitals are names.
pub(crate) fn findings(path: &str, contents: &[u8], scan: &Scan, names: &Names) -> Vec<Finding> {
    let mut findings: Vec<Finding> = scan
        .starts
        .iter()
        .filter(|(_, word)| !needs_capital(word, names))
        .map(|(at, word)| {
            Finding::at(
                path,
                Position::of(contents, *at),
                format!(
                    "this sentence starts with `{word}`, whose capital no name, acronym or \
                     identifier needs; write it in lowercase"
                ),
            )
        })
        .collect();
    findings.extend(scan.semicolons.iter().map(|at| {
        Finding::at(
            path,
            Position::of(contents, *at),
            "this semicolon chains two clauses in a comment; split them into sentences",
        )
    }));
    findings.extend(scan.dividers.iter().map(|at| {
        Finding::at(
            path,
            Position::of(contents, *at),
            "this comment is a divider, which the writing guide leaves out",
        )
    }));
    findings.sort_by_key(Finding::position);
    findings
}

/// a comment's line: its text after the marker, and the byte of the file the text starts at.
#[derive(Debug)]
struct Line {
    at: usize,
    end: usize,
}

/// every comment of the file as lines of prose, the lines of one comment together.
fn blocks(language: Language, path: &str, text: &str) -> Vec<Vec<Line>> {
    let mut blocks: Vec<Vec<Line>> = Vec::new();
    let mut last: Option<(usize, &str)> = None;
    for comment in comments::comments(language, path, text.as_bytes()) {
        let raw = &text[comment.clone()];
        let marker = comments::line_marker(raw);
        let Some(marker) = marker else {
            blocks.push(block_lines(text, comment.start, comment.end));
            last = None;
            continue;
        };
        let at = comment.start + marker.len();
        let line = Line {
            at: at + usize::from(text[at..].starts_with(' ')),
            end: comment.end,
        };
        // a line comment goes on the one before when only the indentation of the next line lies
        // between them.
        let follows = last.is_some_and(|(end, previous)| {
            previous == marker
                && text[end..comment.start]
                    .bytes()
                    .filter(|&b| b == b'\n')
                    .count()
                    == 1
                && text[end..comment.start].trim().is_empty()
        });
        match blocks.last_mut() {
            Some(block) if follows => block.push(line),
            _ => blocks.push(vec![line]),
        }
        last = Some((comment.end, marker));
    }
    blocks
}

/// a block comment's lines, its opening and closing markers and each line's leading `*` taken off.
fn block_lines(text: &str, start: usize, end: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut at = start;
    for line in text[start..end].split_inclusive('\n') {
        let mut from = at;
        let mut to = at + line.trim_end_matches(['\n', '\r']).len();
        if from == start {
            from += comments::block_opener(&text[from..]).map_or(0, str::len);
        } else {
            from += line.len() - line.trim_start().len();
            if text[from..to].starts_with('*') && !text[from..to].starts_with("*/") {
                from += 1;
            }
        }
        if text[from..to].ends_with("*/") {
            to -= 2;
        }
        lines.push(Line {
            at: from.min(to),
            end: to,
        });
        at += line.len();
    }
    lines
}

impl Scan {
    fn read(&mut self, text: &str, block: &[Line]) {
        // a licence or third-party notice stays exactly as written.
        if block
            .iter()
            .any(|line| text[line.at..line.end].contains("Copyright"))
        {
            return;
        }
        let mut starts_sentence = true;
        let mut fenced = false;
        for line in block {
            let body = &text[line.at..line.end];
            let trimmed = body.trim_start();
            let offset = line.at + body.len() - trimmed.len();
            if trimmed.is_empty() {
                starts_sentence = true;
                continue;
            }
            if trimmed.starts_with("```") {
                fenced = !fenced;
                starts_sentence = true;
                continue;
            }
            if fenced || trimmed.starts_with('|') {
                continue;
            }
            if is_divider(trimmed) {
                self.dividers.push(offset);
                continue;
            }
            if trimmed.starts_with('#') {
                starts_sentence = true;
                continue;
            }
            let (item, rest) = list_item(trimmed);
            if item {
                starts_sentence = true;
            }
            let rest_at = offset + trimmed.len() - rest.len();
            self.read_words(rest, rest_at, &mut starts_sentence);
        }
    }

    fn read_words(&mut self, text: &str, at: usize, starts_sentence: &mut bool) {
        let mut code = false;
        let mut words = words(text).peekable();
        while let Some((start, word)) = words.next() {
            let next = words.peek().map(|&(_, next)| next);
            let ticks = word.matches('`').count();
            let in_code = code || word.starts_with('`');
            if ticks % 2 == 1 {
                code = !code;
            }
            if in_code {
                *starts_sentence = false;
                continue;
            }
            if word.ends_with(';')
                && next.is_some_and(|next| next.starts_with(|c: char| c.is_lowercase()))
            {
                self.semicolons.push(at + start + word.len() - 1);
            }
            let core = word.trim_start_matches(['(', '"', '\'', '[', '*', '_']);
            let core_at = at + start + word.len() - core.len();
            let bare = core.trim_end_matches(|c: char| !c.is_alphanumeric());
            if bare.chars().all(char::is_alphabetic) && !bare.is_empty() {
                let capital = bare.chars().next().is_some_and(char::is_uppercase);
                if capital && *starts_sentence {
                    self.starts.push((core_at, bare.to_owned()));
                } else if capital && bare.chars().skip(1).all(char::is_lowercase) {
                    self.counts.entry(bare.to_lowercase()).or_default().0 += 1;
                } else if !capital
                    && bare.chars().all(char::is_lowercase)
                    // a package named with its version, as "tokio 1.54.1" cites one, is written
                    // in lowercase by convention, so it says nothing about how the tree writes it.
                    && !next.is_some_and(|next| next.starts_with(|c: char| c.is_ascii_digit()))
                {
                    self.counts.entry(bare.to_owned()).or_default().1 += 1;
                }
            } else if *starts_sentence && core.chars().next().is_some_and(char::is_uppercase) {
                self.starts.push((core_at, core.to_owned()));
            }
            *starts_sentence = ends_sentence(word);
        }
    }
}

/// each whitespace-separated word of `text`, with where it starts.
fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.split_ascii_whitespace()
        .map(move |word| (word.as_ptr() as usize - text.as_ptr() as usize, word))
}

/// whether `trimmed`, a line of a comment, is only a run of a divider's characters.
fn is_divider(trimmed: &str) -> bool {
    let trimmed = trimmed.trim_end();
    trimmed.chars().count() >= 3 && trimmed.chars().all(|c| "-=*#~_+/".contains(c))
}

/// whether `trimmed` opens a list item, and the text after the item's marker.
fn list_item(trimmed: &str) -> (bool, &str) {
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            return (true, rest);
        }
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && trimmed[digits..].starts_with(". ") {
        return (true, &trimmed[digits + 2..]);
    }
    (false, trimmed)
}

fn ends_sentence(word: &str) -> bool {
    let word = word.trim_end_matches([')', '"', '\'', ']', '*', '_']);
    !ABBREVIATIONS.contains(&word.to_lowercase().as_str())
        && !word.ends_with("..")
        && (word.ends_with('.') || word.ends_with('?') || word.ends_with('!'))
}

/// whether `word`, which starts a sentence with a capital, needs it.
fn needs_capital(word: &str, names: &Names) -> bool {
    let core = word.trim_end_matches(|c: char| ".,;:!?)\"'".contains(c));
    let identifier = core
        .chars()
        .any(|c| c.is_ascii_digit() || "_:/.<>()[]{}=#$@-'&".contains(c));
    let acronym = core.chars().count() >= 2 && core.chars().all(|c| c.is_uppercase());
    let inner_capital = core.chars().skip(1).any(char::is_uppercase);
    identifier || acronym || inner_capital || names.is_name(core)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(files: &[(&str, &str)]) -> Vec<String> {
        let scans: Vec<Scan> = files
            .iter()
            .map(|(path, text)| scan(path, text.as_bytes()))
            .collect();
        let names = Names::of(&scans);
        files
            .iter()
            .zip(&scans)
            .flat_map(|((path, text), scan)| findings(path, text.as_bytes(), scan, &names))
            .map(|finding| finding.to_string())
            .collect()
    }

    #[test]
    fn a_needless_capital_at_any_sentence_start_fails() {
        let rust = "// The first.\n// a second. Then a third\n// goes on. and a fourth, the end, then more.\n";
        assert_eq!(
            found(&[("a.rs", rust)]),
            [
                "a.rs:1:4: this sentence starts with `The`, whose capital no name, acronym or \
                 identifier needs; write it in lowercase",
                "a.rs:2:14: this sentence starts with `Then`, whose capital no name, acronym or \
                 identifier needs; write it in lowercase",
            ]
        );
    }

    // a name is what the tree writes capitalized mid-sentence. acronyms, identifiers and markers
    // need their capitals too.
    #[test]
    fn names_acronyms_identifiers_and_markers_keep_their_capitals() {
        let rust = "// Nix reads it. NAR bytes. SessionName is a type. TODO: wait.\n\
                    // `Code` stays. Foo::bar is a path. ok, built by Nix and Nix.\n";
        assert!(
            found(&[("a.rs", rust)]).is_empty(),
            "{:?}",
            found(&[("a.rs", rust)])
        );
    }

    #[test]
    fn a_word_written_lowercase_more_often_isnt_a_name() {
        let shell = "# Cargo runs. the cargo command, cargo again, Cargo once.\n";
        assert_eq!(found(&[("a.sh", shell)]).len(), 1);
    }

    #[test]
    fn code_headings_tables_and_new_comments_reset_or_pass() {
        let rust = "/// a doc, the start.\n///\n/// # Panics\n///\n/// ```\n/// Not prose.\n/// ```\n\
                    /// | Table | Row |\nfn a() {}\n/* A block\n * goes on. The second. */\n";
        let found = found(&[("a.rs", rust)]);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].starts_with("a.rs:10:4: ") && found[1].starts_with("a.rs:11:13: "));
    }

    // a word written in lowercase only beside its version is a package's name, a word the tree
    // never writes in lowercase is a name, and a notice is passed over.
    #[test]
    fn versions_names_never_written_lowercase_and_notices_pass() {
        let rust = "// Tokio wakes it, as tokio 1.54.1 does. Levenshtein distance. the end.\n\
                    fn a() {}\n// Copyright (c) someone\n// The above notice stays.\n";
        let found = found(&[("a.rs", rust)]);
        assert!(found.is_empty(), "{found:?}");
    }

    // a semicolon between two clauses of prose is refused, and one in inline code or before a
    // capitalized word, such as a name, passes.
    #[test]
    fn a_semicolon_between_clauses_fails() {
        let rust = "// it waits; the writer goes on.\n// read `a; b` as code.\nfn a() {}\n// one; Nix reads it.\n";
        let found = found(&[("a.rs", rust)]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("a.rs:1:12: "), "{found:?}");
    }

    #[test]
    fn a_divider_fails() {
        let nix = "# ----------\n{ }\n# -- not one\n";
        assert_eq!(
            found(&[("a.nix", nix)]),
            ["a.nix:1:3: this comment is a divider, which the writing guide leaves out"]
        );
    }
}
