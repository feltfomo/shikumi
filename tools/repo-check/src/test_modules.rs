//! the test-module check: a `#[cfg(test)]` module in a crate's source that holds tests is named
//! `tests`, as docs/guides/rust-style.md's Tests section has unit tests live. a test-only module
//! holding none, such as a shared fixture or a probe, is left alone.

use crate::rust::{self, ident};
use crate::{Finding, Position};

/// a crate's source, where unit tests live beside the code they test.
pub(crate) fn applies(path: &str) -> bool {
    rust::applies(path) && path.contains("/src/")
}

/// the attributes that make a function a test.
const TESTS: [&[u8]; 2] = [b"#[test]", b"#[tokio::test"];

/// every `#[cfg(test)]` module of `path`'s `contents` that holds tests under a name other than
/// `tests`, at its attribute. a file module is read through `read`, at the path Rust takes for it:
/// its `#[path]`, or `name.rs` or `name/mod.rs` in its parent's directory.
pub(crate) fn check(
    path: &str,
    contents: &[u8],
    read: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> Vec<Finding> {
    let mut is_code = vec![false; contents.len()];
    rust::code(contents, |at| is_code[at] = true);
    let mut findings = Vec::new();
    for at in 0..contents.len() {
        if !is_code[at] || !contents[at..].starts_with(b"#[cfg(test)]") {
            continue;
        }
        let Some(module) = module_after(contents, at + b"#[cfg(test)]".len()) else {
            continue;
        };
        if module.name == b"tests" {
            continue;
        }
        let holds = match module.body {
            Body::Inline(from, to) => holds_tests(&contents[from..to], &is_code[from..to]),
            Body::File(named) => read(&module_file(path, module.name, named))
                .is_some_and(|file| file_holds_tests(&file)),
        };
        if holds {
            findings.push(Finding::at(
                path,
                Position::of(contents, at),
                format!(
                    "the test module `{}` holds tests; name it `tests`, at the bottom of the file \
                     it tests, as docs/guides/rust-style.md says",
                    String::from_utf8_lossy(module.name)
                ),
            ));
        }
    }
    findings
}

/// a module an attribute stands before.
struct Module<'a> {
    name: &'a [u8],
    body: Body<'a>,
}

enum Body<'a> {
    /// its braces' insides, by place in the file.
    Inline(usize, usize),
    /// a file of its own, with the `#[path]` it names, if any.
    File(Option<&'a str>),
}

/// the module declared after `from`, past any further attributes and a visibility; none where
/// something else follows.
fn module_after(contents: &[u8], from: usize) -> Option<Module<'_>> {
    let mut at = skip_space(contents, from);
    let mut named = None;
    while contents[at..].starts_with(b"#[") {
        let end = at + contents[at..].iter().position(|&byte| byte == b']')?;
        let attribute = std::str::from_utf8(&contents[at + 2..end]).ok()?;
        if let Some(value) = attribute.trim().strip_prefix("path") {
            named = value
                .trim()
                .strip_prefix('=')?
                .trim()
                .strip_prefix('"')?
                .strip_suffix('"');
        }
        at = skip_space(contents, end + 1);
    }
    let (word, mut after) = ident(contents, at);
    if word == b"pub" {
        after = skip_space(contents, after);
        if contents.get(after) == Some(&b'(') {
            after += contents[after..].iter().position(|&byte| byte == b')')? + 1;
        }
        at = skip_space(contents, after);
    }
    let (keyword, after) = ident(contents, at);
    if keyword != b"mod" {
        return None;
    }
    let (name, after) = ident(contents, skip_space(contents, after));
    let at = skip_space(contents, after);
    let body = match contents.get(at)? {
        b';' => Body::File(named),
        b'{' => Body::Inline(at + 1, closing(contents, at)?),
        _ => return None,
    };
    Some(Module { name, body })
}

/// where the brace opening at `open` closes, its strings and comments passed over.
fn closing(contents: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut found = None;
    rust::code(&contents[open..], |at| {
        if found.is_some() {
            return;
        }
        match contents[open + at] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    found = Some(open + at);
                }
            }
            _ => {}
        }
    });
    found
}

/// whether the code of `contents`, `is_code` marking which bytes are code, holds a test.
fn holds_tests(contents: &[u8], is_code: &[bool]) -> bool {
    (0..contents.len())
        .any(|at| is_code[at] && TESTS.iter().any(|test| contents[at..].starts_with(test)))
}

fn file_holds_tests(contents: &[u8]) -> bool {
    let mut is_code = vec![false; contents.len()];
    rust::code(contents, |at| is_code[at] = true);
    holds_tests(contents, &is_code)
}

/// the file Rust reads for the module `name` declared in `parent`: its `#[path]`, from `parent`'s
/// directory, or else `name.rs` beside the files of `parent`'s own directory, which is
/// `parent`'s directory for a `lib.rs`, `main.rs` or `mod.rs` and its stem's otherwise. only the
/// first of `name.rs` and `name/mod.rs` that the caller tracks is read, so the `.rs` form is
/// tried and the other left to a module that uses it.
fn module_file(parent: &str, name: &[u8], named: Option<&str>) -> String {
    let (dir, file) = parent.rsplit_once('/').unwrap_or(("", parent));
    let joined = match named {
        Some(named) => format!("{dir}/{named}"),
        None => {
            let name = String::from_utf8_lossy(name);
            match file {
                "lib.rs" | "main.rs" | "mod.rs" => format!("{dir}/{name}.rs"),
                _ => format!("{dir}/{}/{name}.rs", file.trim_end_matches(".rs")),
            }
        }
    };
    normalized(&joined)
}

/// `path` with its `.` and `..` parts taken out, as the tracked list names files.
fn normalized(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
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

    fn found(contents: &str, files: &[(&str, &str)]) -> Vec<usize> {
        let read = |path: &str| {
            files
                .iter()
                .find(|(file, _)| *file == path)
                .map(|(_, contents)| contents.as_bytes().to_vec())
        };
        check("crates/a/src/lib.rs", contents.as_bytes(), &read)
            .iter()
            .map(|finding| finding.position().map_or(0, |position| position.line))
            .collect()
    }

    // a test-only module holding a test under another name is refused, inline or as a file of
    // its own, a `#[path]` one included; `tests` itself passes.
    #[test]
    fn a_test_module_holding_tests_under_another_name_is_refused() {
        assert_eq!(
            found(
                "#[cfg(test)]\nmod checks {\n    #[test]\n    fn a() {}\n}\n",
                &[]
            ),
            [1]
        );
        assert_eq!(
            found(
                "fn f() {}\n#[cfg(test)]\npub(crate) mod end_tests;\n",
                &[(
                    "crates/a/src/end_tests.rs",
                    "#[tokio::test]\nasync fn a() {}\n"
                )]
            ),
            [2]
        );
        assert_eq!(
            found(
                "#[cfg(test)]\n#[path = \"../tests/common.rs\"]\nmod common;\n",
                &[("crates/a/tests/common.rs", "#[test]\nfn a() {}\n")]
            ),
            [1]
        );
        assert_eq!(
            found(
                "#[cfg(test)]\nmod tests {\n    #[test]\n    fn a() {}\n}\n",
                &[]
            ),
            Vec::<usize>::new()
        );
    }

    // a fixture or probe module with no test in it passes, as does a `#[test]` only quoted or
    // commented, and a file module its caller doesn't track.
    #[test]
    fn a_test_module_holding_no_test_passes() {
        let none: Vec<usize> = Vec::new();
        assert_eq!(
            found("#[cfg(test)]\nmod fixtures {\n    pub fn f() {}\n}\n", &[]),
            none
        );
        assert_eq!(
            found(
                "#[cfg(test)]\nmod planted {\n    // #[test]\n    const A: &str = \"#[test]\";\n}\n",
                &[]
            ),
            none
        );
        assert_eq!(
            found(
                "#[cfg(test)]\nmod fixtures;\n",
                &[("crates/a/src/fixtures.rs", "pub fn f() {}\n")]
            ),
            none
        );
        assert_eq!(found("#[cfg(test)]\nmod untracked;\n", &[]), none);
    }
}
