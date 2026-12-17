//! the errors check: an `impl Error for` is empty, as docs/guides/rust-style.md's Errors section
//! has it. an error's message holds its cause, so a body, a `source` that returns the cause again,
//! would print it twice under a reporter that walks the chain.

use crate::rust::{self, group_end, ident, skip_space};
use crate::{Finding, Position};

pub(crate) fn check(path: &str, contents: &[u8]) -> Vec<Finding> {
    let code = rust::masked(contents);
    let mut findings = Vec::new();
    for at in 0..code.len() {
        if !word_at(&code, at, b"impl") {
            continue;
        }
        let mut next = skip_space(&code, at + 4);
        if code.get(next) == Some(&b'<') {
            next = skip_space(&code, past_generics(&code, next));
        }
        let (trait_path, after) = path_at(&code, next);
        if trait_path != "Error" && !trait_path.ends_with("error::Error") {
            continue;
        }
        let (keyword, after) = ident(&code, skip_space(&code, after));
        if keyword != b"for" {
            continue;
        }
        let Some(open) = code[after..]
            .iter()
            .position(|&byte| byte == b'{' || byte == b';')
            .map(|offset| after + offset)
            .filter(|&open| code[open] == b'{')
        else {
            continue;
        };
        let close = group_end(&code, open);
        if code[open + 1..close.saturating_sub(1)]
            .iter()
            .any(|byte| !byte.is_ascii_whitespace())
        {
            findings.push(Finding::at(
                path,
                Position::of(contents, at),
                "this `impl Error` has a body; an error's message holds its cause and its `source` \
                 returns none, as docs/guides/rust-style.md's Errors section says, so leave it \
                 empty",
            ));
        }
    }
    findings
}

fn word_at(code: &[u8], at: usize, word: &[u8]) -> bool {
    code[at..].starts_with(word)
        && !rust::ident_byte(at.checked_sub(1).map(|before| code[before]))
        && !rust::ident_byte(code.get(at + word.len()).copied())
}

/// past the `<...>` opening at `open`.
fn past_generics(code: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    for (at, &byte) in code.iter().enumerate().skip(open) {
        match byte {
            b'<' => depth += 1,
            b'>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return at + 1;
                }
            }
            _ => {}
        }
    }
    code.len()
}

/// the path starting at `from`, its segments joined by `::`, and where it ends.
fn path_at(code: &[u8], from: usize) -> (String, usize) {
    let mut path = String::new();
    let mut at = from;
    loop {
        let (segment, end) = ident(code, at);
        if segment.is_empty() {
            return (path, at);
        }
        path.push_str(&String::from_utf8_lossy(segment));
        if code[end..].starts_with(b"::") {
            path.push_str("::");
            at = end + 2;
        } else {
            return (path, end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(source: &str) -> Vec<usize> {
        check("a.rs", source.as_bytes())
            .iter()
            .map(|finding| finding.position().unwrap().line)
            .collect()
    }

    #[test]
    fn an_error_impl_with_a_body_fails() {
        let source = "impl std::error::Error for A {\n    fn source(&self) -> Option<&dyn Error> { None }\n}\n\
                      impl<T> Error for B<T> { fn description(&self) -> &str { \"b\" } }\n";
        assert_eq!(lines(source), [1, 4]);
    }

    // an empty one passes, and so do other traits named like it and a `From` for an error.
    #[test]
    fn an_empty_error_impl_and_other_impls_pass() {
        let source = "impl std::error::Error for A {}\nimpl Error for B {\n}\n\
                      impl From<io::Error> for C { fn from(e: io::Error) -> Self { C } }\n\
                      impl MyError for D { fn f() {} }\n// impl Error for E { fn x() {} }\n";
        assert!(lines(source).is_empty());
    }
}
