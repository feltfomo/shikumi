//! the test-module check. a `#[cfg(test)]` module in a crate's source that holds tests is named
//! `tests`, as docs/guides/rust-style.md's Tests section has unit tests live. a test-only module
//! holding none, such as a shared fixture or a probe, is left alone.

use crate::rust::{self, group_end, ident, skip_space};
use crate::{Finding, Position};

/// a crate's source, where unit tests live beside the code they test.
pub(crate) fn applies(path: &str) -> bool {
    rust::applies(path) && path.contains("/src/")
}

/// the attributes that make a function a test.
const TESTS: [&[u8]; 2] = [b"#[test]", b"#[tokio::test"];

/// every `#[cfg(test)]` module of `path`'s `contents` that holds tests under a name other than
/// `tests`, at its attribute. a file module is read through `read`, at the path [`module_file`]
/// gives.
pub(crate) fn check(
    path: &str,
    contents: &[u8],
    read: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> Vec<Finding> {
    let code = rust::masked(contents);
    let mut findings = Vec::new();
    for at in 0..contents.len() {
        if !code[at..].starts_with(b"#[cfg(test)]") {
            continue;
        }
        let Some(module) = module_after(contents, &code, at + b"#[cfg(test)]".len()) else {
            continue;
        };
        if module.name == b"tests" {
            continue;
        }
        let holds = match module.body {
            Body::Inline(from, to) => holds_tests(&code[from..to]),
            Body::File(named) => module_files(path, module.name, named)
                .iter()
                .find_map(|file| read(file))
                .is_some_and(|file| holds_tests(&rust::masked(&file))),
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

/// the module declared after `from`, past any further attributes and a visibility, read from
/// `contents` and its code `code`. none where something else follows.
fn module_after<'a>(contents: &'a [u8], code: &[u8], from: usize) -> Option<Module<'a>> {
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
        b'{' => Body::Inline(at + 1, group_end(code, at).checked_sub(1)?),
        _ => return None,
    };
    Some(Module { name, body })
}

/// whether `code`, a file's code with its comments and literals blanked, holds a test.
fn holds_tests(code: &[u8]) -> bool {
    TESTS
        .iter()
        .any(|test| code.windows(test.len()).any(|window| window == *test))
}

/// the files Rust reads for the module `name` declared in `parent`, the first that exists. with a
/// `#[path]`, it's that path from `parent`'s directory. otherwise it's `name.rs` or
/// `name/mod.rs` in the directory of `parent`'s own modules, which is `parent`'s directory for a
/// `lib.rs`, `main.rs` or `mod.rs` and its stem's otherwise.
fn module_files(parent: &str, name: &[u8], named: Option<&str>) -> Vec<String> {
    let (dir, file) = parent.rsplit_once('/').unwrap_or(("", parent));
    if let Some(named) = named {
        return vec![crate::normalized(&format!("{dir}/{named}"))];
    }
    let name = String::from_utf8_lossy(name);
    let modules = match file {
        "lib.rs" | "main.rs" | "mod.rs" => dir.to_owned(),
        _ => format!("{dir}/{}", file.trim_end_matches(".rs")),
    };
    [
        format!("{modules}/{name}.rs"),
        format!("{modules}/{name}/mod.rs"),
    ]
    .iter()
    .map(|path| crate::normalized(path))
    .collect()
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
    // its own, a `#[path]` one included. `tests` itself passes.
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

    // a file module may live in `name/mod.rs` as well as `name.rs`, and its tests count the same.
    #[test]
    fn a_test_module_in_its_own_directory_is_read() {
        assert_eq!(
            found(
                "#[cfg(test)]\nmod checks;\n",
                &[("crates/a/src/checks/mod.rs", "#[test]\nfn a() {}\n")]
            ),
            [1]
        );
    }
}
