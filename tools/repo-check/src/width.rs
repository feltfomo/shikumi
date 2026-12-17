//! the width check: no comment line, and no Markdown line, runs past [`WIDTH`] columns. rustfmt
//! and nixfmt lay code out to that width and wrap neither comments nor prose, so only this check
//! holds them to it.
//!
//! a line over the width passes when it can't break: when the word that crosses the width
//! wouldn't fit on a line of its own either, such as a long link. a Markdown table row and a line
//! of a fenced code block pass too, since neither can wrap. `docs/records/` is passed over, as a
//! record isn't edited once written.

use crate::comments::{self, Language};
use crate::{Finding, Position};

/// rustfmt's `max_width` and nixfmt's `--width`, both at their defaults here.
pub(crate) const WIDTH: usize = 100;

pub(crate) fn applies(path: &str) -> bool {
    comments::applies(path) || (path.ends_with(".md") && !path.starts_with("docs/records/"))
}

pub(crate) fn check(path: &str, contents: &[u8]) -> Vec<Finding> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return vec![Finding::file(
            path,
            "isn't UTF-8, so its width can't be read",
        )];
    };
    let over = match Language::of(path) {
        Some(language) => source(language, path, text),
        None => markdown(text),
    };
    over.into_iter()
        .map(|(line, columns)| {
            Finding::at(
                path,
                Position {
                    line,
                    column: WIDTH + 1,
                },
                format!(
                    "this line is {columns} columns wide, past the {WIDTH} the style guides set; \
                     wrap it"
                ),
            )
        })
        .collect()
}

/// each line of a source file that holds a comment and runs past the width where it could break,
/// with its width.
fn source(language: Language, path: &str, text: &str) -> Vec<(usize, usize)> {
    let comments = comments::comments(language, path, text.as_bytes());
    let mut over = Vec::new();
    let mut start = 0;
    let mut next = comments.iter().peekable();
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let end = start + line.len();
        while next.next_if(|comment| comment.end <= start).is_some() {}
        // where the line's comment text starts: past its marker and the space after it.
        let text_start = next
            .peek()
            .filter(|comment| comment.start < end)
            .map(|comment| {
                let from = comment.start.max(start);
                // a block comment's later lines start with its `*`, if any.
                let raw = &text[from..end];
                let marker = comments::line_marker(raw)
                    .or_else(|| comments::block_opener(raw))
                    .map_or_else(
                        || {
                            let body = raw.trim_start();
                            raw.len() - body.len() + usize::from(body.starts_with('*'))
                        },
                        str::len,
                    );
                text[start..from + marker].chars().count() + 1
            });
        if let Some(text_start) = text_start
            && let Some(columns) =
                breakable_overflow(line.trim_end_matches(['\n', '\r']), text_start)
        {
            over.push((index + 1, columns));
        }
        start = end;
    }
    over
}

/// each Markdown line past the width where it could break, with its width. the parser says which
/// bytes are a fenced or indented code block or a table, whose lines can't wrap.
fn markdown(text: &str) -> Vec<(usize, usize)> {
    use pulldown_cmark::{Event, Parser, Tag};
    let mut unwrapped = Vec::new();
    for (event, range) in Parser::new_ext(text, crate::MARKDOWN).into_offset_iter() {
        if let Event::Start(Tag::CodeBlock(_) | Tag::Table(_)) = event {
            unwrapped.push(range);
        }
    }
    let mut over = Vec::new();
    let mut start = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let at = start;
        start += line.len();
        if unwrapped.iter().any(|range| range.contains(&at)) {
            continue;
        }
        let line = line.trim_end_matches(['\n', '\r']);
        let trimmed = line.trim_start();
        // a list item's continuation lines start under its text, past its marker.
        let indentation = line.len() - trimmed.len();
        let item = ["- ", "* ", "+ "]
            .into_iter()
            .any(|marker| trimmed.starts_with(marker));
        let text_start = indentation + if item { 2 } else { 0 };
        if let Some(columns) = breakable_overflow(line, text_start) {
            over.push((index + 1, columns));
        }
    }
    over
}

/// the width of `line` when it runs past [`WIDTH`] and the word crossing it would fit on a line of
/// its own that starts at column `text_start`, counted from 0.
fn breakable_overflow(line: &str, text_start: usize) -> Option<usize> {
    let columns = line.chars().count();
    if columns <= WIDTH {
        return None;
    }
    let chars: Vec<char> = line.chars().collect();
    let mut word_start = WIDTH;
    while word_start > 0 && !chars[word_start - 1].is_whitespace() {
        word_start -= 1;
    }
    let word_end = (WIDTH..columns)
        .find(|&at| chars[at].is_whitespace())
        .unwrap_or(columns);
    let fits_alone = text_start + (word_end - word_start) <= WIDTH;
    // a word that starts the text can't move to a line of its own: it already has one.
    (fits_alone && word_start > text_start).then_some(columns)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(path: &str, text: &str) -> Vec<usize> {
        check(path, text.as_bytes())
            .iter()
            .map(|finding| finding.position().unwrap().line)
            .collect()
    }

    fn words(count: usize) -> String {
        vec!["word"; count].join(" ")
    }

    // a comment line past the width fails. code past it is rustfmt's, and a long word that can't
    // break, such as a link, passes.
    #[test]
    fn a_comment_line_past_the_width_fails_where_it_could_break() {
        let long = format!("// {}\n", words(25));
        let code = format!("let a = \"{}\";\n", "x".repeat(120));
        let link = format!("// see https://{}\n", "x".repeat(110));
        let text = format!("{long}{code}{link}// short\n");
        assert_eq!(lines("a.rs", &text), [1]);
        assert_eq!(lines("a.nix", &text.replace("// ", "# ")), [1]);
    }

    #[test]
    fn a_trailing_comment_counts_from_where_its_line_starts() {
        let text = format!("let a = 1; // {}\n", words(22));
        assert_eq!(lines("a.rs", &text), [1]);
    }

    #[test]
    fn markdown_prose_fails_but_tables_and_code_blocks_pass() {
        let long = words(25);
        let text =
            format!("{long}\n\n| a |\n| --- |\n| {long} |\n\n```\n{long}\n```\n\n- {long}\n");
        assert_eq!(lines("docs/a.md", &text), [1, 11]);
        assert!(applies("docs/a.md") && !applies("docs/records/a.md"));
    }

    #[test]
    fn a_line_at_the_width_passes() {
        let text = format!("// {}\n", "x".repeat(WIDTH - 3));
        assert!(lines("a.rs", &text).is_empty());
    }
}
