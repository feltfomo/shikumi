//! the closed-sets check: no array or `vec!` written out by hand lists every variant of an enum,
//! since nothing fails when a variant is added and the list isn't. `closed_set!` makes such a list
//! from the enum's own definition. a constant table whose rows each name one variant counts too,
//! since a column of tuples that names every variant is the same list.
//!
//! the enums are every fieldless enum written in the tracked Rust, by name, and every set a
//! `closed_set!` declares, in either of its forms. a list is any array or `vec!` literal, after a
//! keyword such as `in` too, and not an index or an attribute. a list matches an enum when its
//! paths end in exactly that enum's variants and start with its name or `Self`. a list of some
//! variants, for a reason of its own, passes.

use std::collections::{BTreeMap, BTreeSet};

use crate::rust::{self, group_end, skip_space};
use crate::{Finding, Position};

/// one Rust file as the check reads it, read once: its code with comments and literals blanked,
/// its fieldless enums, and where each `const` or `static` keyword in it starts, in order.
#[derive(Debug)]
pub(crate) struct File {
    path: String,
    code: Vec<u8>,
    enums: Vec<(String, BTreeSet<String>)>,
    constants: Vec<usize>,
}

pub(crate) fn read(path: &str, contents: &[u8]) -> File {
    let code = rust::masked(contents);
    let enums = enums(&code);
    let mut constants: Vec<usize> = ["const", "static"]
        .into_iter()
        .flat_map(|word| words(&code, word.as_bytes()))
        .collect();
    constants.sort_unstable();
    File {
        path: path.to_owned(),
        code,
        enums,
        constants,
    }
}

/// every fieldless enum of the tracked Rust, by name, with the files that define one of that name
/// and its variants. names and files are kept in order, so which enum a finding names never
/// depends on the order files were read in.
#[derive(Debug, Default)]
pub(crate) struct Enums(BTreeMap<String, BTreeMap<String, BTreeSet<String>>>);

impl Enums {
    pub(crate) fn of(files: &[File]) -> Self {
        let mut enums = Self::default();
        for file in files {
            for (name, variants) in &file.enums {
                enums
                    .0
                    .entry(name.clone())
                    .or_default()
                    .insert(file.path.clone(), variants.clone());
            }
        }
        enums
    }

    /// the enum whose variants are exactly `variants`, named `prefix` or, for `Self`, the one
    /// `path` defines, or else the first by name.
    fn every_variant_of(
        &self,
        prefix: &str,
        variants: &BTreeSet<String>,
        path: &str,
    ) -> Option<&str> {
        let matches = |defined: &BTreeMap<String, BTreeSet<String>>| {
            defined.values().any(|set| set == variants)
        };
        if prefix != "Self" {
            return self
                .0
                .get_key_value(prefix)
                .filter(|(_, defined)| matches(defined))
                .map(|(name, _)| name.as_str());
        }
        let own = self
            .0
            .iter()
            .find(|(_, defined)| defined.get(path).is_some_and(|set| set == variants));
        own.or_else(|| self.0.iter().find(|(_, defined)| matches(defined)))
            .map(|(name, _)| name.as_str())
    }
}

/// every list in `file` that names every variant of one of `enums`.
pub(crate) fn check(file: &File, enums: &Enums) -> Vec<Finding> {
    let code = &file.code;
    let mut findings = Vec::new();
    for (at, rows) in lists(code) {
        let columns = rows.first().map_or(0, Vec::len);
        if rows.len() < 2 || rows.iter().any(|row| row.len() != columns) {
            continue;
        }
        // rows of tuples are a hand-kept table only as a constant. in a function they're values
        // computed there, which may name every variant of a small enum by chance, as a table's
        // columns name every alignment.
        if columns > 1 && !initializes_a_constant(file, at) {
            continue;
        }
        for column in 0..columns {
            let elements = rows.iter().map(|row| text(code, row[column].clone()));
            let Some((prefix, variants)) = variants_of(elements) else {
                continue;
            };
            if variants.len() != rows.len() {
                continue;
            }
            if let Some(name) = enums.every_variant_of(prefix, &variants, &file.path) {
                findings.push(Finding::at(
                    &file.path,
                    Position::of(code, at),
                    format!(
                        "this list names every variant of `{name}` by hand, so a variant added \
                         to `{name}` is left out of it without a failure; make `{name}` with \
                         `closed_set!` and read its `ALL` or its columns"
                    ),
                ));
                break;
            }
        }
    }
    findings
}

fn text(code: &[u8], range: std::ops::Range<usize>) -> &str {
    std::str::from_utf8(&code[range]).unwrap_or("").trim()
}

/// each `enum Name { ... }` whose variants all carry no fields, with its variants, and each set a
/// `closed_set!` writes as `Name { ... }`, the form a serialized set takes. an attribute or a
/// discriminant is passed over, and so is what a `closed_set!` writes after a variant's `=>` or
/// `=`.
fn enums(code: &[u8]) -> Vec<(String, BTreeSet<String>)> {
    let mut found = serialized_sets(code);
    for start in words(code, b"enum") {
        let (name, mut next) = rust::ident(code, skip_space(code, start + 4));
        if name.is_empty() {
            continue;
        }
        let name = String::from_utf8_lossy(name).into_owned();
        next = skip_space(code, next);
        if code.get(next) == Some(&b'(') {
            next = skip_space(code, group_end(code, next));
        }
        if code.get(next) != Some(&b'{') {
            continue;
        }
        let end = group_end(code, next);
        if let Some(variants) = variants(&code[next + 1..end.saturating_sub(1)]) {
            found.push((name, variants));
        }
    }
    found
}

/// each `closed_set! { Name { ... } }` in `code`, with its variants. a set written as an `enum`
/// inside the macro is left to [`enums`].
fn serialized_sets(code: &[u8]) -> Vec<(String, BTreeSet<String>)> {
    let mut found = Vec::new();
    for start in words(code, b"closed_set") {
        let bang = start + b"closed_set".len();
        if code.get(bang) != Some(&b'!') {
            continue;
        }
        let open = skip_space(code, bang + 1);
        if code.get(open) != Some(&b'{') {
            continue;
        }
        let mut at = skip_space(code, open + 1);
        while code.get(at) == Some(&b'#') {
            at = skip_space(code, group_end(code, skip_space(code, at + 1)));
        }
        let (name, next) = rust::ident(code, at);
        if name.is_empty() || name == b"enum" || name == b"pub" {
            continue;
        }
        let body = skip_space(code, next);
        if code.get(body) != Some(&b'{') {
            continue;
        }
        let end = group_end(code, body);
        if let Some(variants) = variants(&code[body + 1..end.saturating_sub(1)]) {
            found.push((String::from_utf8_lossy(name).into_owned(), variants));
        }
    }
    found
}

/// an enum body's variants, or none when one of them carries fields.
fn variants(body: &[u8]) -> Option<BTreeSet<String>> {
    let mut variants = BTreeSet::new();
    let mut at = 0;
    loop {
        at = skip_space(body, at);
        if at >= body.len() {
            return Some(variants);
        }
        if body[at] == b'#' {
            let open = skip_space(body, at + 1);
            at = group_end(body, open);
            continue;
        }
        let (variant, next) = rust::ident(body, at);
        if variant.is_empty() {
            return None;
        }
        variants.insert(String::from_utf8_lossy(variant).into_owned());
        at = skip_space(body, next);
        match body.get(at) {
            Some(b'(' | b'{') => return None,
            Some(b'=') => at = item_end(body, at),
            _ => {}
        }
        at = skip_space(body, at);
        if body.get(at) == Some(&b',') {
            at += 1;
        }
    }
}

/// whether the list opening at `at` is what a `const` or `static` item is set to: the nearest
/// such keyword before it starts the item, with no `;` or brace between them outside brackets.
fn initializes_a_constant(file: &File, at: usize) -> bool {
    let before = file.constants.partition_point(|&keyword| keyword < at);
    let Some(&keyword) = before
        .checked_sub(1)
        .and_then(|last| file.constants.get(last))
    else {
        return false;
    };
    let mut depth = 0usize;
    for &byte in &file.code[keyword..at] {
        match byte {
            b'[' | b'(' => depth += 1,
            b']' | b')' => depth = depth.saturating_sub(1),
            b';' | b'{' | b'}' if depth == 0 => return false,
            _ => {}
        }
    }
    true
}

/// the keywords a list literal can follow, where a word before a `[` would otherwise make it an
/// index.
const LIST_KEYWORDS: [&[u8]; 4] = [b"in", b"return", b"break", b"yield"];

/// each list literal in `code`, `[a, b]` or `vec![a, b]`, at its opening bracket, as rows of byte
/// ranges: each element, or a tuple element's parts.
fn lists(code: &[u8]) -> Vec<(usize, Vec<Vec<std::ops::Range<usize>>>)> {
    let mut found = Vec::new();
    for (at, &byte) in code.iter().enumerate() {
        if byte != b'[' {
            continue;
        }
        // an attribute's brackets and an index or slice's aren't lists. a keyword before the
        // bracket, as in `for x in [..]` or `return [..]`, opens one.
        let last = code[..at]
            .iter()
            .rposition(|byte| !byte.is_ascii_whitespace());
        let indexes = match last.map(|last| code[last]) {
            Some(b'#' | b']' | b')') => true,
            Some(byte) if rust::ident_byte(Some(byte)) => {
                let end = last.map_or(0, |last| last + 1);
                let start = code[..end]
                    .iter()
                    .rposition(|&byte| !rust::ident_byte(Some(byte)))
                    .map_or(0, |before| before + 1);
                !LIST_KEYWORDS.contains(&&code[start..end])
            }
            _ => false,
        };
        if indexes && !code[..at].ends_with(b"vec!") {
            continue;
        }
        let end = group_end(code, at);
        let rows = split(code, at + 1, end.saturating_sub(1))
            .into_iter()
            .map(|element| {
                let (from, to) = trimmed(code, element);
                if code[from] == b'(' && code[to - 1] == b')' && to - from >= 2 {
                    split(code, from + 1, to - 1)
                } else {
                    std::iter::once(from..to).collect()
                }
            })
            .collect();
        found.push((at, rows));
    }
    found
}

/// `range` of `code` without its leading and trailing whitespace, as its ends.
fn trimmed(code: &[u8], range: std::ops::Range<usize>) -> (usize, usize) {
    let from = skip_space(code, range.start).min(range.end);
    let to = code[from..range.end]
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(from, |last| from + last + 1);
    (from, to.max(from + 1).min(range.end.max(from + 1)))
}

/// the prefix and the variants `elements` name, when each is a path `Prefix::Variant` with one
/// prefix for them all.
fn variants_of<'a>(elements: impl Iterator<Item = &'a str>) -> Option<(&'a str, BTreeSet<String>)> {
    let mut prefix: Option<&str> = None;
    let mut variants = BTreeSet::new();
    for element in elements {
        let (path, variant) = element.rsplit_once("::")?;
        let head = path.rsplit("::").next()?.trim_start_matches('&').trim();
        let is_ident = |text: &str| {
            !text.is_empty()
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        };
        if !is_ident(head) || !is_ident(variant) {
            return None;
        }
        match prefix {
            Some(prefix) if prefix != head => return None,
            Some(_) => {}
            None => prefix = Some(head),
        }
        variants.insert(variant.to_owned());
    }
    Some((prefix?, variants))
}

/// the ranges of `code[from..to]` between its top-level commas, a blank last one dropped.
fn split(code: &[u8], from: usize, to: usize) -> Vec<std::ops::Range<usize>> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = from;
    for (at, &byte) in code.iter().enumerate().take(to).skip(from) {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(start..at);
                start = at + 1;
            }
            _ => {}
        }
    }
    if code[start..to]
        .iter()
        .any(|byte| !byte.is_ascii_whitespace())
    {
        parts.push(start..to);
    }
    parts
}

/// where the item starting at `from` ends: its comma at the top level, or the body's end.
fn item_end(code: &[u8], from: usize) -> usize {
    let mut at = from;
    while at < code.len() {
        match code[at] {
            b'(' | b'[' | b'{' => at = group_end(code, at),
            b',' => return at,
            _ => at += 1,
        }
    }
    at
}

/// where `word` stands alone in `code`, in order.
fn words<'a>(code: &'a [u8], word: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    code.windows(word.len())
        .enumerate()
        .filter(move |&(start, window)| {
            window == word
                && !rust::ident_byte(start.checked_sub(1).map(|before| code[before]))
                && !rust::ident_byte(code.get(start + word.len()).copied())
        })
        .map(|(start, _)| start)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(files: &[(&str, &str)]) -> Vec<String> {
        let read: Vec<File> = files
            .iter()
            .map(|(path, text)| read(path, text.as_bytes()))
            .collect();
        let enums = Enums::of(&read);
        read.iter()
            .flat_map(|file| check(file, &enums))
            .map(|finding| finding.to_string())
            .collect()
    }

    fn lines(files: &[(&str, &str)]) -> Vec<usize> {
        found(files)
            .iter()
            .map(|finding| finding.split(':').nth(1).unwrap().parse().unwrap())
            .collect()
    }

    const KIND: &str = "#[derive(Debug)]\npub enum Kind {\n    /// a.\n    A,\n    B = 2,\n    #[default]\n    C,\n}\n";

    #[test]
    fn a_list_of_every_variant_fails_however_its_written() {
        let uses = "impl Kind {\n    const ALL: [Self; 3] = [Self::A, Self::B, Self::C];\n}\n\
                    const EVERY: &[Kind] = &[Kind::C, Kind::A, Kind::B];\n\
                    fn f() -> Vec<Kind> { vec![crate::Kind::A, crate::Kind::B, crate::Kind::C] }\n\
                    const NAMES: [(&str, Kind); 3] = [(\"a\", Kind::A), (\"b\", Kind::B), (\"c\", Kind::C)];\n";
        assert_eq!(lines(&[("kind.rs", KIND), ("uses.rs", uses)]), [2, 4, 5, 6]);
    }

    #[test]
    fn a_list_of_some_variants_or_an_index_passes() {
        let uses = "const EARLY: [Kind; 2] = [Kind::A, Kind::B];\n\
                    fn g(a: [u8; 3]) -> u8 { a[0] }\n\
                    // [Kind::A, Kind::B, Kind::C] in a comment\n\
                    const S: &str = \"[Kind::A, Kind::B, Kind::C]\";\n";
        assert!(lines(&[("kind.rs", KIND), ("uses.rs", uses)]).is_empty());
    }

    // a function's rows of values may name every variant by chance. only a constant's are a table.
    #[test]
    fn rows_computed_in_a_function_pass() {
        let uses =
            "fn f(a: u8) -> [(u8, Kind); 3] { [(a, Kind::A), (a, Kind::B), (a, Kind::C)] }\n";
        assert!(lines(&[("kind.rs", KIND), ("uses.rs", uses)]).is_empty());
    }

    // a list a keyword opens, as a `for` loop's or a `return`'s, is a list, not an index.
    #[test]
    fn a_list_after_a_keyword_fails() {
        let uses = "fn f() { for kind in [Kind::A, Kind::B, Kind::C] {} }\n\
                    fn g() -> [Kind; 3] { return [Kind::C, Kind::B, Kind::A]; }\n";
        assert_eq!(lines(&[("kind.rs", KIND), ("uses.rs", uses)]), [1, 2]);
    }

    // a set a contract serializes is written without `enum`, and it's a set too.
    #[test]
    fn a_serialized_closed_set_is_a_set() {
        let set = "shikumi_closed::closed_set! {\n    /// codes.\n    Code {\n        \
                   /// a.\n        Unknown = \"unknown\": \"not known\",\n        \
                   Missing = \"missing\": \"not there\",\n    }\n}\n\
                   const C: [Code; 2] = [Code::Unknown, Code::Missing];\n";
        assert_eq!(lines(&[("set.rs", set)]), [9]);
    }

    // an enum whose variants carry fields is no closed set, and a `closed_set!` body is one.
    #[test]
    fn only_fieldless_enums_and_closed_sets_are_sets() {
        let data = "enum Shape { Dot, Line(u8) }\nconst S: [Shape; 1] = [Shape::Dot];\n";
        let set = "closed_set! {\n    pub(crate) enum Mode (name: &'static str) {\n        \
                   Fast => { name: \"fast\" },\n        Slow => { name: \"slow\" },\n    }\n}\n\
                   const M: [Mode; 2] = [Mode::Fast, Mode::Slow];\n";
        assert_eq!(lines(&[("data.rs", data), ("set.rs", set)]), [7]);
    }

    // two enums with one set of variants: a `Self` list names its own file's, whichever file was
    // read first, so the finding is the same on every run.
    #[test]
    fn a_self_list_names_its_own_file_s_enum_whatever_the_order() {
        let first = "enum Alpha { On, Off }\n";
        let second = "enum Beta { On, Off }\nimpl Beta {\n    const ALL: [Self; 2] = [Self::On, Self::Off];\n}\n";
        let named = |files: &[(&str, &str)]| {
            found(files)
                .into_iter()
                .map(|finding| finding.contains("of `Beta`"))
                .collect::<Vec<_>>()
        };
        assert_eq!(named(&[("a.rs", first), ("b.rs", second)]), [true]);
        assert_eq!(named(&[("b.rs", second), ("a.rs", first)]), [true]);
    }
}
