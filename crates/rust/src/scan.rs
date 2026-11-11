//! what a Rust source file names that the compiler may read: the files of the modules it declares
//! without a body, `#[path]` ones included, and the targets of `include!`, `include_str!` and
//! `include_bytes!` given a literal path, or `concat!(env!("CARGO_MANIFEST_DIR"), ...)` of one.
//! a file Git doesn't track enters a unit's source only when a source names it, so this is what
//! puts a new module or a new included file in front of the compiler before Git knows it.
//!
//! a module's file depends on how rustc reached the declaring file, which bytes alone don't say,
//! so what's kept for a file is where each declaration sits, and the source's layout resolves it
//! for each way the file is read (rustc 1.99.0 `rustc_expand/src/module.rs`). a declaration at
//! the top of a crate root, a `mod.rs` or a `#[path]` file names files beside it; one in any other
//! `foo.rs` names files under `foo/`; an inline module adds its name, or its `#[path]`, as a
//! directory; and a `#[path]` on a module without a body is relative to the declaring file's
//! directory, under the inline modules around it. it doesn't evaluate `#[cfg]`, and names both of
//! a module's places, since only files that exist are taken. a name a macro builds some other way
//! isn't seen, and its file reaches the compiler only once Git tracks it. it reads the file
//! through any buffer, a byte at a time, so a file is never needed whole in memory.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// a path a source file names.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) enum Name {
    /// a module's file: `path` relative to the naming file's directory, behind the naming file's
    /// own name as a directory when `stem` and the file is read as a `foo.rs` rather than a crate
    /// root, a `mod.rs` or a `#[path]` file. `owns` says the module's file is read the second way,
    /// so its own declarations are beside it.
    Module {
        stem: bool,
        path: String,
        owns: bool,
    },
    /// an included file, relative to the naming file's directory.
    Beside(String),
    /// an included file, relative to the package's directory, through `CARGO_MANIFEST_DIR`.
    Manifest(String),
}

/// what a source file names, sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Named(pub(crate) Vec<Name>);

/// the longest string literal kept: a path is far shorter, and a long literal is text.
const LITERAL_MAX: usize = 4096;

/// the identifiers the patterns below match on; any other is a name only after `mod`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keyword {
    Mod,
    Path,
    Include,
    Concat,
    Env,
}

impl Keyword {
    fn of(word: &[u8]) -> Option<Self> {
        Some(match word {
            b"mod" => Self::Mod,
            b"path" => Self::Path,
            b"include" | b"include_str" | b"include_bytes" => Self::Include,
            b"concat" => Self::Concat,
            b"env" => Self::Env,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Keyword(Keyword),
    /// an identifier right after `mod`, the one place its text matters.
    Module(String),
    /// any other identifier.
    Word,
    Punct(u8),
    Str(String),
    /// `include!(concat!(env!("CARGO_MANIFEST_DIR")`, so far, waiting for the rest of the path.
    Manifest,
}

/// how many tokens the patterns look back over: the longest, an include of
/// `concat!(env!("CARGO_MANIFEST_DIR")`, is eleven.
const WINDOW: usize = 11;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Code,
    Ident,
    LineComment,
    /// a block comment, nested this deep, having just seen a `/` or `*` that may start or end one.
    Block {
        depth: u32,
        slash: bool,
        star: bool,
    },
    Str {
        escaped: bool,
    },
    /// after `r` or `br`, counting the `#`s before a raw string's quote.
    RawOpen {
        hashes: u32,
    },
    Raw {
        hashes: u32,
    },
    /// a raw string's closing quote, with this many of its `#`s seen.
    RawClose {
        hashes: u32,
        seen: u32,
    },
    /// after a `'`: a char literal or a lifetime, told apart by what follows.
    Quote {
        read: u32,
        escaped: bool,
    },
}

/// an inline module the scan is inside: the directory its declarations' files are under, relative
/// to the declaring file's, whether that's behind the file's own name as [`Name::Module`] says,
/// and the depth its body opened at.
#[derive(Debug)]
struct Inline {
    dir: String,
    stem: bool,
    depth: u32,
}

/// reads a source file's bytes and says what it names; any other file's, nothing.
#[derive(Debug)]
pub(crate) struct Scanner {
    /// whether the file is Rust source at all.
    active: bool,
    state: State,
    text: Vec<u8>,
    window: VecDeque<Token>,
    depth: u32,
    inline: Vec<Inline>,
    /// a `#[path = "..."]` waiting for the module it's on.
    path: Option<String>,
    named: Vec<Name>,
}

impl Scanner {
    /// a scanner for the file at `key`, a path relative to the workspace.
    pub(crate) fn for_file(key: &str) -> Self {
        Self {
            active: key.ends_with(".rs"),
            state: State::Code,
            text: Vec::new(),
            window: VecDeque::with_capacity(WINDOW + 1),
            depth: 0,
            inline: Vec::new(),
            path: None,
            named: Vec::new(),
        }
    }

    fn byte(&mut self, byte: u8) {
        match self.state {
            State::Code => self.code(byte),
            State::Ident => {
                if byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80 {
                    self.text.push(byte);
                } else if byte == b'"' && matches!(self.text.as_slice(), b"r" | b"br" | b"cr") {
                    self.text.clear();
                    self.state = State::Raw { hashes: 0 };
                } else if byte == b'#' && matches!(self.text.as_slice(), b"r" | b"br" | b"cr") {
                    self.text.clear();
                    self.state = State::RawOpen { hashes: 1 };
                } else if byte == b'"' && matches!(self.text.as_slice(), b"b" | b"c") {
                    self.text.clear();
                    self.state = State::Str { escaped: false };
                } else {
                    self.end_ident();
                    self.code(byte);
                }
            }
            State::LineComment => {
                if byte == b'\n' {
                    self.state = State::Code;
                }
            }
            State::Block { depth, slash, star } => {
                self.state = match byte {
                    b'*' if slash => State::Block {
                        depth: depth + 1,
                        slash: false,
                        star: false,
                    },
                    b'/' if star && depth == 1 => State::Code,
                    b'/' if star => State::Block {
                        depth: depth - 1,
                        slash: false,
                        star: false,
                    },
                    _ => State::Block {
                        depth,
                        slash: byte == b'/',
                        star: byte == b'*',
                    },
                };
            }
            State::Str { escaped } => match byte {
                _ if escaped => {
                    self.literal(byte);
                    self.state = State::Str { escaped: false };
                }
                b'\\' => self.state = State::Str { escaped: true },
                b'"' => self.end_literal(),
                _ => self.literal(byte),
            },
            State::RawOpen { hashes } => match byte {
                b'#' => self.state = State::RawOpen { hashes: hashes + 1 },
                b'"' => self.state = State::Raw { hashes },
                // `r#ident`, a raw identifier.
                _ => {
                    self.state = State::Ident;
                    self.byte(byte);
                }
            },
            State::Raw { hashes } => {
                if byte == b'"' {
                    if hashes == 0 {
                        self.end_literal();
                    } else {
                        self.state = State::RawClose { hashes, seen: 0 };
                    }
                } else {
                    self.literal(byte);
                }
            }
            State::RawClose { hashes, seen } => {
                if byte == b'#' && seen + 1 == hashes {
                    self.end_literal();
                } else if byte == b'#' {
                    self.state = State::RawClose {
                        hashes,
                        seen: seen + 1,
                    };
                } else {
                    // the quote and its `#`s were the string's own.
                    self.literal(b'"');
                    for _ in 0..seen {
                        self.literal(b'#');
                    }
                    self.state = State::Raw { hashes };
                    self.byte(byte);
                }
            }
            State::Quote { read, escaped } => match byte {
                b'\\' if read == 0 => {
                    self.state = State::Quote {
                        read: 1,
                        escaped: true,
                    }
                }
                // the character an escape stands for, a quote among them.
                _ if escaped && read == 1 => self.state = State::Quote { read: 2, escaped },
                b'\'' if read > 0 => self.state = State::Code,
                // a lifetime: a name and no closing quote, which never names a file.
                _ if !escaped && read > 0 && (byte & 0xc0) != 0x80 => {
                    self.state = State::Code;
                    self.code(byte);
                }
                _ => {
                    self.state = State::Quote {
                        read: read + 1,
                        escaped,
                    }
                }
            },
        }
    }

    fn code(&mut self, byte: u8) {
        match byte {
            b'/' if self.text == b"/" => {
                self.text.clear();
                self.state = State::LineComment;
            }
            b'*' if self.text == b"/" => {
                self.text.clear();
                self.state = State::Block {
                    depth: 1,
                    slash: false,
                    star: false,
                };
            }
            _ if self.text == b"/" => {
                self.text.clear();
                self.token(Token::Punct(b'/'));
                self.code(byte);
            }
            b'/' => self.text.push(b'/'),
            b'"' => self.state = State::Str { escaped: false },
            b'\'' => {
                self.state = State::Quote {
                    read: 0,
                    escaped: false,
                }
            }
            _ if byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80 => {
                self.text.push(byte);
                self.state = State::Ident;
            }
            _ if byte.is_ascii_whitespace() || byte.is_ascii_digit() => {}
            _ => self.token(Token::Punct(byte)),
        }
    }

    fn end_ident(&mut self) {
        if self.state != State::Ident {
            return;
        }
        let token = match Keyword::of(&self.text) {
            Some(keyword) => Token::Keyword(keyword),
            None if self.window.back() == Some(&Token::Keyword(Keyword::Mod)) => {
                Token::Module(String::from_utf8_lossy(&self.text).into_owned())
            }
            None => Token::Word,
        };
        self.text.clear();
        self.state = State::Code;
        self.token(token);
    }

    fn literal(&mut self, byte: u8) {
        if self.text.len() < LITERAL_MAX {
            self.text.push(byte);
        }
    }

    fn end_literal(&mut self) {
        let text = String::from_utf8_lossy(&self.text).into_owned();
        self.text.clear();
        self.state = State::Code;
        self.token(Token::Str(text));
    }

    fn token(&mut self, token: Token) {
        match &token {
            Token::Punct(b'{') => self.depth += 1,
            Token::Punct(b'}') => {
                if self
                    .inline
                    .last()
                    .is_some_and(|inline| inline.depth == self.depth)
                {
                    self.inline.pop();
                }
                self.depth = self.depth.saturating_sub(1);
            }
            _ => {}
        }
        self.push(token);
        self.matched();
    }

    fn push(&mut self, token: Token) {
        if self.window.len() == WINDOW {
            self.window.pop_front();
        }
        self.window.push_back(token);
    }

    /// the patterns that name a file, matched against the window's end.
    fn matched(&mut self) {
        use Keyword::{Concat, Env, Include, Mod, Path};
        use Token::{Keyword as K, Manifest, Module, Punct, Str};
        match self.window.make_contiguous() {
            // `#[path = "..."]`
            [
                ..,
                Punct(b'#'),
                Punct(b'['),
                K(Path),
                Punct(b'='),
                Str(value),
                Punct(b']'),
            ] => {
                self.path = Some(value.clone());
            }
            [.., K(Mod), Module(name), Punct(b';')] => {
                let name = name.clone();
                let path = self.path.take();
                self.module(&name, path.as_deref());
            }
            [.., K(Mod), Module(name), Punct(b'{')] => {
                let name = name.clone();
                let (dir, stem) = self.position();
                // an inline module's `#[path]` is its directory, from the module it's in, which at
                // the top of a file is the file's own directory, never under its name.
                let inline = match self.path.take() {
                    Some(path) => Inline {
                        dir: format!("{dir}{path}/"),
                        stem: stem && !dir.is_empty(),
                        depth: self.depth,
                    },
                    None => Inline {
                        dir: format!("{dir}{name}/"),
                        stem,
                        depth: self.depth,
                    },
                };
                self.inline.push(inline);
            }
            [.., Punct(b';' | b'{' | b'}')] => self.path = None,
            // `include_str!("...")`, in any of a macro's brackets.
            [
                ..,
                K(Include),
                Punct(b'!'),
                Punct(b'(' | b'[' | b'{'),
                Str(value),
            ] => {
                self.named.push(Name::Beside(value.clone()));
            }
            [
                ..,
                K(Include),
                Punct(b'!'),
                Punct(b'('),
                K(Concat),
                Punct(b'!'),
                Punct(b'('),
                K(Env),
                Punct(b'!'),
                Punct(b'('),
                Str(variable),
                Punct(b')'),
            ] if variable == "CARGO_MANIFEST_DIR" => {
                self.push(Manifest);
            }
            [.., Manifest, Punct(b','), Str(value)] => {
                let value = value.trim_start_matches('/').to_owned();
                self.named.push(Name::Manifest(value));
            }
            _ => {}
        }
    }

    /// where the scan is: the inline modules' directory and whether it's behind the file's name,
    /// which at the top of the file it is, for a file read as a `foo.rs`.
    fn position(&self) -> (String, bool) {
        self.inline.last().map_or((String::new(), true), |inline| {
            (inline.dir.clone(), inline.stem)
        })
    }

    /// a module declared without a body: its file is `name.rs`, read as a `foo.rs`, or
    /// `name/mod.rs`, which owns its directory, where the scan is; with `#[path]`, the file it
    /// says, relative to the declaring file's directory under the inline modules around it.
    fn module(&mut self, name: &str, path: Option<&str>) {
        let (dir, stem) = self.position();
        match path {
            Some(path) => self.named.push(Name::Module {
                stem: stem && !dir.is_empty(),
                path: format!("{dir}{path}"),
                owns: true,
            }),
            None => {
                for (path, owns) in [
                    (format!("{name}.rs"), false),
                    (format!("{name}/mod.rs"), true),
                ] {
                    self.named.push(Name::Module {
                        stem,
                        path: format!("{dir}{path}"),
                        owns,
                    });
                }
            }
        }
    }
}

impl shikumi_stat::Reader for Scanner {
    type Out = Named;
    // a change to what the scan names, for the same bytes, changes this, so no stat cache serves
    // an older scan's names.
    const IDENTITY: &'static str = "shikumi-rust names 2";

    fn update(&mut self, bytes: &[u8]) {
        if self.active {
            for &byte in bytes {
                self.byte(byte);
            }
        }
    }

    fn finish(mut self) -> Named {
        self.end_ident();
        self.named.sort_unstable();
        self.named.dedup();
        Named(self.named)
    }
}

#[cfg(test)]
mod tests {
    use shikumi_stat::Reader;

    use super::*;

    fn scan(file: &str, text: &str) -> Vec<Name> {
        let mut scanner = Scanner::for_file(file);
        scanner.update(text.as_bytes());
        scanner.finish().0
    }

    fn beside(names: &[&str]) -> Vec<Name> {
        let mut names: Vec<Name> = names
            .iter()
            .map(|&name| Name::Beside(name.to_owned()))
            .collect();
        names.sort();
        names
    }

    /// modules' files, each `(stem, path, owns)`, sorted as a scan's names are.
    fn modules(names: &[(bool, &str, bool)]) -> Vec<Name> {
        let mut names: Vec<Name> = names
            .iter()
            .map(|&(stem, path, owns)| Name::Module {
                stem,
                path: path.to_owned(),
                owns,
            })
            .collect();
        names.sort();
        names
    }

    // a module without a body is `name.rs`, read as a `foo.rs`, or `name/mod.rs`, which owns its
    // directory, behind the file's own name when the file is a `foo.rs`; an inline module adds
    // its name as a directory.
    #[test]
    fn a_module_without_a_body_names_both_its_places() {
        assert_eq!(
            scan(
                "src/lib.rs",
                "pub(crate) mod a;\nmod b { mod c; }\nmod d {}\n"
            ),
            modules(&[
                (true, "a.rs", false),
                (true, "a/mod.rs", true),
                (true, "b/c.rs", false),
                (true, "b/c/mod.rs", true),
            ])
        );
    }

    // `#[path]` on a module without a body is relative to the file's directory, never behind its
    // name at the top of the file, and inside an inline module, under it. on an inline module it's
    // that module's directory, and what's declared in it is never behind the file's name.
    #[test]
    fn a_path_attribute_names_its_file_from_where_it_sits() {
        assert_eq!(
            scan("x.rs", "#[path = \"gen/y.rs\"]\npub mod y;\nmod z;"),
            modules(&[
                (false, "gen/y.rs", true),
                (true, "z.rs", false),
                (true, "z/mod.rs", true),
            ])
        );
        assert_eq!(
            scan(
                "x.rs",
                "#[path = \"q\"] mod b { mod c; #[path = \"r.rs\"] mod d; }\n\
                 mod e { #[path = \"s.rs\"] mod f; }"
            ),
            modules(&[
                (false, "q/c.rs", false),
                (false, "q/c/mod.rs", true),
                (false, "q/r.rs", true),
                (true, "e/s.rs", true),
            ])
        );
    }

    #[test]
    fn an_include_names_its_literal_path_or_one_from_the_manifest() {
        let mut expected = beside(&["../README.md", "c.txt", "data/a.bin"]);
        expected.push(Name::Manifest("gen/b.rs".to_owned()));
        expected.sort();
        assert_eq!(
            scan(
                "src/lib.rs",
                "#[doc = include_str!(\"../README.md\")]\n\
                 const A: &[u8] = include_bytes!(\"data/a.bin\");\n\
                 include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/gen/b.rs\"));\n\
                 include!(concat!(env!(\"OUT_DIR\"), \"/out.rs\"));\n\
                 const C: &str = include_str![\"c.txt\"];"
            ),
            expected
        );
    }

    // what looks like a declaration inside a comment or a literal isn't one, and a literal's
    // quote inside a char, a raw string or an escape doesn't end or start one.
    #[test]
    fn comments_strings_chars_and_lifetimes_hide_nothing_and_name_nothing() {
        let text = "// mod a;\n/* mod b; /* nested */ mod c; */\n\
                    const S: &str = \"mod d; \\\" include_str!(\\\"e\\\")\";\n\
                    const R: &str = r##\"mod f; \"# include_str!(\"g\") \"##;\n\
                    const Q: char = '\"';\nconst E: char = '\\'';\n\
                    fn h<'a>(x: &'a str) {}\nmod i;";
        assert_eq!(
            scan("src/lib.rs", text),
            modules(&[(true, "i.rs", false), (true, "i/mod.rs", true)])
        );
    }

    // a file read a byte at a time names what it names read whole, wherever a buffer splits it.
    #[test]
    fn what_a_file_names_doesnt_depend_on_how_it_s_read() {
        let text = "#[path = \"p.rs\"] mod a; /* x */ mod b { mod c; }\n\
                    const X: &str = include_str!(\"d.txt\");\nlet r = r##\"q\"#\"##;";
        let whole = scan("src/lib.rs", text);
        let mut scanner = Scanner::for_file("src/lib.rs");
        for byte in text.as_bytes() {
            scanner.update(std::slice::from_ref(byte));
        }
        assert_eq!(scanner.finish().0, whole);
        assert!(whole.contains(&Name::Beside("d.txt".to_owned())));
    }

    #[test]
    fn a_file_that_isn_t_rust_names_nothing() {
        assert!(scan("README.md", "mod a; include_str!(\"x\")").is_empty());
    }
}
