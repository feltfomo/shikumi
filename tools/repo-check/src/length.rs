//! the docs length check: the writing guide's targets for a page and for a block of prose, held by
//! the gate. a page under `docs/` longer than [`PAGE_LINES`] lines, or a paragraph or list item of
//! more than [`BLOCK_SENTENCES`] sentences, fails unless it carries a marker giving the reason it
//! goes over, and a marker on a page or block within its target fails too, so none outlives its
//! reason. `docs/records/` is exempt: a record isn't edited once written, as the maintaining guide
//! says.
//!
//! prose is read through the Markdown parser, so fenced code, tables and headings aren't blocks, and
//! inline code counts as one word.

use pulldown_cmark::{Event, Parser, Tag, TagEnd};

use crate::{Finding, Position};

/// the most lines a page under `docs/` holds without a [`Marker::Page`].
pub(crate) const PAGE_LINES: usize = 400;

/// the most sentences a paragraph or list item holds without a [`Marker::Block`].
pub(crate) const BLOCK_SENTENCES: usize = 5;

/// words that end in a full stop without ending a sentence.
const ABBREVIATIONS: &[&str] = &["e.g.", "i.e.", "cf.", "vs."];

/// an HTML comment that lets a page or a block go over its target, written as
/// `<!-- long-page: <reason> -->` on a line of its own anywhere on the page, or as
/// `<!-- long-block: <reason> -->` inside the paragraph or item, after its text, since a comment
/// that starts a line would end the paragraph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    Page,
    Block,
}

impl Marker {
    const ALL: [Self; 2] = [Self::Page, Self::Block];

    const fn name(self) -> &'static str {
        match self {
            Self::Page => "long-page",
            Self::Block => "long-block",
        }
    }

    /// the marker `html` is and its reason, which is empty when the marker gives none, or `None`
    /// when `html` is no marker.
    fn read(html: &str) -> Option<(Self, &str)> {
        let inner = html
            .trim()
            .strip_prefix("<!--")?
            .strip_suffix("-->")?
            .trim();
        Self::ALL.into_iter().find_map(|marker| {
            let rest = inner.strip_prefix(marker.name())?;
            match rest.strip_prefix(':') {
                Some(reason) => Some((marker, reason.trim())),
                None => rest.is_empty().then_some((marker, "")),
            }
        })
    }

    fn usage(self) -> String {
        format!("<!-- {}: <reason> -->", self.name())
    }
}

/// the guide that states these targets to writers, which the check holds to naming them.
pub(crate) const GUIDE: &str = "docs/guides/writing.md";

/// what the guide has to say for its targets and markers to be the ones this check holds.
fn guide_phrases() -> [String; 4] {
    [
        format!("{BLOCK_SENTENCES} sentences"),
        format!("{PAGE_LINES} lines"),
        Marker::Page.usage(),
        Marker::Block.usage(),
    ]
}

/// whether `path` is a page this check reads.
pub(crate) fn applies(path: &str) -> bool {
    path.starts_with("docs/")
        && !path.starts_with("docs/records/")
        && crate::links::is_markdown(path)
}

/// one paragraph or list item being read. a list item is counted whole: the paragraphs a loose
/// item holds are its own text, and only a nested item is a block of its own.
#[derive(Debug)]
struct Block {
    start: usize,
    item: bool,
    /// its own prose, inline code as one word, without the bold or italic label that opens it.
    text: String,
    /// whether any of its prose has been read, so a label is only what comes first.
    begun: bool,
    /// the reason its marker gives, once one is read.
    marker: Option<String>,
    /// whether prose came after its marker, which belongs after all of it.
    after_marker: bool,
}

impl Block {
    fn new(start: usize, item: bool) -> Self {
        Self {
            start,
            item,
            text: String::new(),
            begun: false,
            marker: None,
            after_marker: false,
        }
    }
}

/// every page or block of `path` past its target without a marker, and every marker that's out of
/// place, gives no reason or marks nothing past its target.
pub(crate) fn check(path: &str, contents: &[u8]) -> Vec<Finding> {
    let Ok(text) = std::str::from_utf8(contents) else {
        return vec![Finding::file(path, "isn't UTF-8")];
    };
    let mut findings = Vec::new();
    let mut page_marker: Option<(usize, String)> = None;
    let mut blocks: Vec<Block> = Vec::new();
    // for each open paragraph, whether it's a block of its own or part of the item around it.
    let mut paragraphs: Vec<bool> = Vec::new();
    // tables, headings and fenced code hold no blocks, and the label that opens a block isn't
    // counted, so each is a depth that turns reading off.
    let mut unread = 0usize;
    let mut label = 0usize;
    let at = |offset: usize| Position::of(contents, offset);
    let finish = |blocks: &mut Vec<Block>, findings: &mut Vec<Finding>| {
        if let Some(block) = blocks.pop() {
            findings.extend(judge(path, contents, &block));
        }
    };
    for (event, range) in Parser::new_ext(text, crate::MARKDOWN).into_offset_iter() {
        match event {
            Event::Start(Tag::Item) => blocks.push(Block::new(range.start, true)),
            Event::End(TagEnd::Item) => finish(&mut blocks, &mut findings),
            Event::Start(Tag::Paragraph) => match blocks.last_mut() {
                Some(item) if item.item => {
                    item.text.push(' ');
                    paragraphs.push(false);
                }
                _ => {
                    blocks.push(Block::new(range.start, false));
                    paragraphs.push(true);
                }
            },
            Event::End(TagEnd::Paragraph) => {
                if paragraphs.pop() == Some(true) {
                    finish(&mut blocks, &mut findings);
                }
            }
            Event::Start(Tag::Table(_) | Tag::Heading { .. } | Tag::CodeBlock(_)) => unread += 1,
            Event::End(TagEnd::Table | TagEnd::Heading(_) | TagEnd::CodeBlock) => {
                unread = unread.saturating_sub(1);
            }
            Event::Start(Tag::Strong | Tag::Emphasis) => {
                if blocks.last().is_some_and(|block| !block.begun) {
                    label += 1;
                }
            }
            Event::End(TagEnd::Strong | TagEnd::Emphasis) if label > 0 => {
                label -= 1;
                if let Some(block) = blocks.last_mut() {
                    block.begun = true;
                }
            }
            Event::Text(fragment) if unread == 0 => read(&mut blocks, label, &fragment),
            Event::Code(_) if unread == 0 => read(&mut blocks, label, "X"),
            Event::SoftBreak | Event::HardBreak => {
                if let Some(block) = blocks.last_mut() {
                    block.text.push(' ');
                }
            }
            Event::InlineHtml(html) => match Marker::read(&html) {
                Some((Marker::Block, reason)) => match blocks.last_mut() {
                    Some(block) => block.marker = Some(reason.to_owned()),
                    None => findings.push(Finding::at(path, at(range.start), "a long-block marker outside any paragraph or list item marks nothing")),
                },
                Some((Marker::Page, _)) => findings.push(Finding::at(
                    path,
                    at(range.start),
                    format!(
                        "a long-page marker goes on a line of its own, as {}",
                        Marker::Page.usage()
                    ),
                )),
                None => {}
            },
            Event::Html(html) => match Marker::read(&html) {
                Some((Marker::Page, _)) if page_marker.is_some() => findings.push(Finding::at(
                    path,
                    at(range.start),
                    "a second long-page marker; a page gives its one reason in one marker",
                )),
                Some((Marker::Page, reason)) => {
                    page_marker = Some((range.start, reason.to_owned()));
                }
                Some((Marker::Block, _)) => findings.push(Finding::at(
                    path,
                    at(range.start),
                    format!(
                        "a long-block marker on a line of its own marks nothing; put it after the block's text, as {}",
                        Marker::Block.usage()
                    ),
                )),
                None => {}
            },
            _ => {}
        }
    }
    let lines = text.lines().count();
    match page_marker {
        None if lines > PAGE_LINES => findings.push(Finding::file(
            path,
            format!(
                "{lines} lines, past the writing guide's target of {PAGE_LINES} for a page; split it by responsibility, or give the reason it stays whole with {}",
                Marker::Page.usage()
            ),
        )),
        Some((start, reason)) if reason.is_empty() => findings.push(Finding::at(
            path,
            at(start),
            format!("a long-page marker gives its reason, as {}", Marker::Page.usage()),
        )),
        Some((start, _)) if lines <= PAGE_LINES => findings.push(Finding::at(
            path,
            at(start),
            format!("{lines} lines is within the target of {PAGE_LINES}, so the long-page marker marks nothing"),
        )),
        _ => {}
    }
    if path == GUIDE {
        findings.extend(
            guide_phrases()
                .into_iter()
                .filter(|phrase| !text.contains(phrase))
                .map(|phrase| {
                    Finding::file(
                        path,
                        format!("doesn't say `{phrase}`, which the docs-length check holds"),
                    )
                }),
        );
    }
    findings.sort_by_key(Finding::position);
    findings
}

/// adds `text` to the innermost open block, unless it's that block's opening label.
fn read(blocks: &mut [Block], label: usize, text: &str) {
    if let Some(block) = blocks.last_mut() {
        if label == 0 {
            block.text.push_str(text);
        }
        block.begun = true;
        if block.marker.is_some() && !text.trim().is_empty() {
            block.after_marker = true;
        }
    }
}

fn judge(path: &str, contents: &[u8], block: &Block) -> Option<Finding> {
    let count = sentences(&block.text);
    let at = Position::of(contents, block.start);
    match &block.marker {
        None if count > BLOCK_SENTENCES => Some(Finding::at(
            path,
            at,
            format!(
                "{count} sentences, past the writing guide's target of {BLOCK_SENTENCES} for a paragraph or list item; split it, or give the reason it stays whole with {}",
                Marker::Block.usage()
            ),
        )),
        Some(_) if block.after_marker => Some(Finding::at(
            path,
            at,
            format!(
                "a long-block marker goes after the block's text, on its last line, as {}",
                Marker::Block.usage()
            ),
        )),
        Some(reason) if reason.is_empty() => Some(Finding::at(
            path,
            at,
            format!(
                "a long-block marker gives its reason, as {}",
                Marker::Block.usage()
            ),
        )),
        Some(_) if count <= BLOCK_SENTENCES => Some(Finding::at(
            path,
            at,
            format!(
                "{count} sentences is within the target of {BLOCK_SENTENCES}, so the long-block marker marks nothing"
            ),
        )),
        _ => None,
    }
}

/// how many sentences `text` holds: each word that ends in a full stop, a question mark or an
/// exclamation mark, past any closing bracket or quote, ends one, and text after the last such word
/// is one more.
fn sentences(text: &str) -> usize {
    let mut count = 0;
    let mut open = false;
    for word in text.split_whitespace() {
        let bare = word.trim_end_matches([')', ']', '"', '\'', '\u{201d}', '\u{2019}']);
        let ends = bare.ends_with(['.', '?', '!'])
            && !ABBREVIATIONS
                .iter()
                .any(|abbreviation| bare.eq_ignore_ascii_case(abbreviation));
        if ends {
            count += 1;
            open = false;
        } else {
            open = true;
        }
    }
    count + usize::from(open)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(page: &str) -> Vec<String> {
        check("docs/page.md", page.as_bytes())
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    fn six() -> String {
        "One. Two. Three. Four. Five. Six.".to_owned()
    }

    #[test]
    fn sentences_are_counted_by_their_ends() {
        assert_eq!(sentences(""), 0);
        assert_eq!(sentences("One"), 1);
        assert_eq!(sentences("One. Two"), 2);
        assert_eq!(
            sentences("It's 2.35.3, as `X` says. Then (it ends.) Done!"),
            3
        );
        assert_eq!(sentences("A tool, e.g. this one, works. Is it? Yes."), 3);
        assert_eq!(sentences("X. X runs."), 2);
    }

    #[test]
    fn a_paragraph_past_the_target_fails_where_it_starts() {
        let found = found(&format!("# Page\n\nFine.\n\n{}\n", six()));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with("docs/page.md:5:1: 6 sentences, past"),
            "{found:?}"
        );
    }

    #[test]
    fn a_list_item_past_the_target_fails_tight_or_loose() {
        let tight = format!("- Fine.\n- {}\n", six());
        let loose = format!("- Fine.\n\n- {}\n", six());
        for page in [tight, loose] {
            let found = found(&page);
            assert_eq!(found.len(), 1, "{page:?}: {found:?}");
            assert!(found[0].contains("6 sentences"), "{found:?}");
        }
    }

    #[test]
    fn a_loose_list_item_is_counted_whole_across_its_paragraphs() {
        let page = "- One. Two. Three. Four.\n\n  Five. Six. Seven. Eight.\n\n- Fine.\n";
        let found = found(page);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with("docs/page.md:1:1: 8 sentences, past"),
            "{found:?}"
        );
    }

    #[test]
    fn a_block_marker_with_text_after_it_is_misplaced() {
        let page = format!("{} <!-- long-block: one rule --> Seven.\n", six());
        let found = found(&page);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("after the block's text"), "{found:?}");
        let item = format!(
            "- {} <!-- long-block: one rule -->\n\n  Then more.\n",
            six()
        );
        let found_item = super::check("docs/page.md", item.as_bytes());
        assert_eq!(found_item.len(), 1, "{found_item:?}");
    }

    #[test]
    fn a_second_long_page_marker_fails() {
        let long = "Line.\n\n".repeat(PAGE_LINES / 2 + 1);
        let page = format!(
            "# Page\n\n<!-- long-page: one reason -->\n\n<!-- long-page: another -->\n\n{long}"
        );
        let found = found(&page);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("second long-page marker"), "{found:?}");
    }

    #[test]
    fn each_block_is_counted_on_its_own() {
        let page = "- Three. Of. These.\n  - Three. More. Here.\n\nOne. Two. Three. Four. Five.\n\nOne. Two.\n";
        assert!(found(page).is_empty(), "{:?}", found(page));
    }

    #[test]
    fn a_bold_label_tables_headings_and_code_are_not_counted() {
        let page = "- **Label.** One. Two. Three. Four. Five.\n\n\
                    # A. B. C. D. E. F.\n\n\
                    | a | b |\n| - | - |\n| A. B. C. | D. E. F. |\n\n\
                    ```text\nA. B. C. D. E. F.\n```\n\n\
                    `a.` `b.` `c.` `d.` `e.` `f.`\n";
        assert!(found(page).is_empty(), "{:?}", found(page));
    }

    #[test]
    fn a_block_marker_with_a_reason_lets_it_go_over() {
        let page = format!(
            "{} <!-- long-block: the steps read as one sequence -->\n\n- {} <!-- long-block: one rule -->\n",
            six(),
            six()
        );
        assert!(found(&page).is_empty(), "{:?}", found(&page));
    }

    #[test]
    fn a_marker_without_a_reason_or_past_nothing_fails() {
        let bare = found(&format!("{} <!-- long-block -->\n", six()));
        assert_eq!(bare.len(), 1, "{bare:?}");
        assert!(bare[0].contains("gives its reason"), "{bare:?}");
        let stale = found("One. Two. <!-- long-block: no need -->\n");
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert!(stale[0].contains("marks nothing"), "{stale:?}");
        let alone = found(&format!("<!-- long-block: misplaced -->\n\n{}\n", six()));
        assert_eq!(alone.len(), 2, "{alone:?}");
        assert!(alone[0].contains("on a line of its own"), "{alone:?}");
        assert!(alone[1].contains("6 sentences"), "{alone:?}");
    }

    #[test]
    fn a_long_page_fails_unless_marked() {
        let long = "Line.\n\n".repeat(PAGE_LINES / 2 + 1);
        let found_long = found(&long);
        assert_eq!(found_long.len(), 1, "{found_long:?}");
        assert!(
            found_long[0].starts_with(&format!("docs/page.md: {} lines, past", PAGE_LINES + 2)),
            "{found_long:?}"
        );
        let marked =
            format!("# Page\n\n<!-- long-page: one table nobody reads in parts -->\n\n{long}");
        assert!(found(&marked).is_empty(), "{:?}", found(&marked));
        let stale = found("# Page\n\n<!-- long-page: short anyway -->\n");
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert!(stale[0].contains("marks nothing"), "{stale:?}");
        let inline = found("Text <!-- long-page: here -->.\n");
        assert_eq!(inline.len(), 1, "{inline:?}");
        assert!(inline[0].contains("on a line of its own"), "{inline:?}");
    }

    #[test]
    fn only_pages_under_docs_outside_the_records_are_read() {
        assert!(applies("docs/capabilities/README.md"));
        assert!(!applies("docs/records/descriptor-table.md"));
        assert!(!applies("README.md"));
    }

    #[test]
    fn the_writing_guide_fails_for_each_target_it_leaves_out() {
        // the guide quotes its markers as code, where they're no markers themselves.
        let quoted: Vec<String> = guide_phrases().iter().map(|p| format!("`{p}`")).collect();
        let whole = quoted.join("\n\n") + "\n";
        assert!(
            check(GUIDE, whole.as_bytes()).is_empty(),
            "{:?}",
            check(GUIDE, whole.as_bytes())
        );
        for phrase in guide_phrases() {
            let without = whole.replace(&phrase, "");
            let found: Vec<String> = check(GUIDE, without.as_bytes())
                .iter()
                .map(ToString::to_string)
                .collect();
            assert_eq!(found.len(), 1, "{phrase}: {found:?}");
            assert!(found[0].contains(&phrase), "{found:?}");
        }
        // another page needn't name them.
        assert!(found("Nothing here.\n").is_empty());
    }
}
