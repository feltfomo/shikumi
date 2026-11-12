//! the lint-silencing check: no tracked Rust file carries an `allow` or `expect` attribute, outer or
//! inner, on its own or inside `cfg_attr`, since docs/reference/rust-style.md has a finding fixed
//! rather than silenced. a workspace lint can't hold that: Clippy's `allow_attributes` refuses
//! `allow` alone, and a lint set to `forbid` refuses both only for that one lint, so this reads the
//! source itself: each attribute's path, in what [`crate::rust`] says is code.

use crate::rust::{self, ident, ident_byte};
use crate::{Finding, Position};

/// the attributes that silence a lint.
const SILENCING: [&str; 2] = ["allow", "expect"];

/// every attribute in `contents` that silences a lint, at its `#`.
pub(crate) fn check(path: &str, contents: &[u8]) -> Vec<Finding> {
    let mut findings = Vec::new();
    rust::code(contents, |at| {
        if contents[at] != b'#' {
            return;
        }
        if let Some(name) = silencing(contents, at) {
            findings.push(Finding::at(
                path,
                Position::of(contents, at),
                format!(
                    "an `{name}` attribute silences a lint; fix the finding instead, as docs/reference/rust-style.md says"
                ),
            ));
        }
    });
    findings
}

/// the silencing attribute whose `#` is at `at`: `allow` or `expect` as the attribute's path, or
/// inside a `cfg_attr`'s attributes.
fn silencing(contents: &[u8], at: usize) -> Option<&'static str> {
    let mut next = skip_space(contents, at + 1);
    if contents.get(next) == Some(&b'!') {
        next = skip_space(contents, next + 1);
    }
    if contents.get(next) != Some(&b'[') {
        return None;
    }
    let (path, after) = ident(contents, skip_space(contents, next + 1));
    if let Some(name) = SILENCING.into_iter().find(|name| name.as_bytes() == path) {
        return Some(name);
    }
    if path != b"cfg_attr" {
        return None;
    }
    // the attributes `cfg_attr` applies follow its condition, up to the bracket that closes it.
    let mut depth = 1;
    let mut at = after;
    while at < contents.len() && depth > 0 {
        match contents[at] {
            b'[' | b'(' => depth += 1,
            b']' | b')' => depth -= 1,
            byte if byte.is_ascii_alphabetic() && !ident_byte(Some(contents[at - 1])) => {
                let (word, end) = ident(contents, at);
                let opens = contents.get(skip_space(contents, end)) == Some(&b'(');
                if let Some(name) = SILENCING.into_iter().find(|name| name.as_bytes() == word)
                    && opens
                {
                    return Some(name);
                }
                at = end;
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    None
}

fn skip_space(contents: &[u8], from: usize) -> usize {
    from + contents[from.min(contents.len())..]
        .iter()
        .take_while(|byte| byte.is_ascii_whitespace())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(source: &str) -> Vec<(usize, usize, String)> {
        check("a.rs", source.as_bytes())
            .into_iter()
            .map(|finding| {
                let position = finding.position().unwrap();
                (position.line, position.column, finding.message().to_owned())
            })
            .collect()
    }

    // every way to write a silencing attribute is found, at its `#`: outer and inner, spaced out,
    // with a reason, and inside a `cfg_attr`.
    #[test]
    fn a_planted_silencing_attribute_is_found() {
        let source = "#[allow(dead_code)]\nfn a() {}\n\
                      mod b {\n    #![expect(unused)]\n}\n\
                      # [ allow ( clippy::todo, reason = \"x\" ) ]\nfn c() {}\n\
                      #[cfg_attr(test, allow(dead_code))]\nfn d() {}\n\
                      #[cfg_attr(not(test), derive(Debug), expect(unused))]\nstruct E;\n";
        let positions: Vec<(usize, usize)> = found(source)
            .into_iter()
            .map(|(line, column, _)| (line, column))
            .collect();
        assert_eq!(positions, [(1, 1), (4, 5), (6, 1), (8, 1), (10, 1)]);
        assert!(
            found("#[expect(dead_code)]\nfn a() {}\n")[0]
                .2
                .contains("`expect`")
        );
    }

    // the words in comments, strings and characters are text, and an attribute whose path only
    // starts with one of the names is another attribute.
    #[test]
    fn text_and_other_attributes_are_not_found() {
        let source = "// #[allow(dead_code)]\n\
                      /* outer /* #[allow(x)] */ #[expect(x)] */\n\
                      const A: &str = \"#[allow(x)] \\\" #[expect(x)]\";\n\
                      const B: &str = r#\"#[allow(x)] \" #[expect(x)]\"#;\n\
                      const C: &[u8] = br\"#[allow(x)]\";\n\
                      const D: char = '#';\n\
                      const E: char = '\\'';\n\
                      fn f<'a>(x: &'a str) -> &'a str { x }\n\
                      #[allowed(x)]\n#[cfg(test)]\n#[cfg_attr(test, derive(Debug))]\n\
                      #[derive(Debug)]\nstruct G;\n";
        assert_eq!(found(source), []);
    }
}
