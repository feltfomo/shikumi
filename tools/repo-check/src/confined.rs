//! the confinement checks. each holds names that only their owners' files may use, and each is
//! one [`Confinement`]. a name counts in a `use`, a path or a call alike, so an import can't hide
//! a call, and a word in a comment or a string is only text.

use std::ops::Range;

use crate::rust;
use crate::{Finding, Position};

/// what the code may not name outside the owners.
#[derive(Debug, Clone, Copy)]
enum Name {
    /// an identifier, wherever it's reached from.
    Ident(&'static [u8]),
    /// `first::second`, with `second` also found inside a `use` group, as in `first::{a, second}`.
    Path(&'static [u8], &'static [u8]),
}

/// a confined name and the finding that names it.
#[derive(Debug, Clone, Copy)]
struct Confined {
    name: Name,
    message: &'static str,
}

/// a file or directory that may use the names, and why it may. a directory ends in `/`.
type Owner = (&'static str, &'static str);

fn holds((owner, _): Owner, path: &str) -> bool {
    if owner.ends_with('/') {
        path.starts_with(owner)
    } else {
        path == owner
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tests {
    Read,
    /// a file under a `tests` directory isn't read, nor a module a cfg makes test-only.
    PassedOver,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Confinement {
    names: &'static [Confined],
    owners: &'static [Owner],
    tests: Tests,
}

/// the file that starts every blocking job.
macro_rules! parallel {
    () => {
        "crates/parallel/src/lib.rs"
    };
}

/// every job the blocking pool runs is started through shikumi-parallel, which records the call
/// that started it for the wake line it ends. a job `tokio::fs` starts itself carries no call,
/// so its wake would name no code, and a program `tokio::process` spawns holds the runtime's
/// worker until the program's exec.
pub(crate) const BLOCKING: Confinement = Confinement {
    names: &[
        Confined {
            name: Name::Ident(b"spawn_blocking"),
            message: concat!(
                "`spawn_blocking` starts a blocking job outside shikumi-parallel; start it with ",
                "`shikumi_parallel::blocking`, `start_blocking` or `batch::side_by_side`, in ",
                parallel!(),
                ", which records the call that started it for the wake it ends"
            ),
        },
        Confined {
            name: Name::Path(b"tokio", b"fs"),
            message: concat!(
                "`tokio::fs` runs its call as a blocking job outside shikumi-parallel, whose wake ",
                "names no call; run the `std::fs` call through ",
                "`shikumi_parallel::blocking` or `start_blocking`, in ",
                parallel!(),
                ", which records the call that started it for the wake it ends"
            ),
        },
        Confined {
            name: Name::Path(b"tokio", b"process"),
            message: concat!(
                "`tokio::process` spawns a program on the thread that asks, which waits there for ",
                "its exec; start it with `shikumi_parallel::process::spawn`, `output` or ",
                "`status`, in crates/parallel/src/process.rs, which spawns it on the blocking pool"
            ),
        },
    ],
    owners: &[(
        "crates/parallel/src/",
        "the crate that starts every blocking job",
    )],
    tests: Tests::Read,
};

/// every tree Shikumi removes goes through shikumi-tree's `remove_tree`, whose doc says what its
/// walk holds that std's remover doesn't. std's and Tokio's removers are both the identifier.
pub(crate) const REMOVAL: Confinement = Confinement {
    names: &[Confined {
        name: Name::Ident(b"remove_dir_all"),
        message: "`remove_dir_all` removes a tree outside shikumi-tree; remove it with \
                  `shikumi_tree::remove_tree`, which gives a directory a program made read-only \
                  back to its owner and holds two descriptors however deep the tree is",
    }],
    owners: &[(
        "crates/tree/",
        "the crate whose walk every tree removal goes through",
    )],
    tests: Tests::Read,
};

/// every program a Shikumi process starts is made by `shikumi_descriptors::command`, which gives
/// it back the descriptor limit the process was started with. std's and Tokio's `Command::new`
/// are both the path.
pub(crate) const SPAWNS: Confinement = Confinement {
    names: &[Confined {
        name: Name::Path(b"Command", b"new"),
        message: "`Command::new` makes a program outside shikumi-descriptors; make it with \
                  `shikumi_descriptors::command`, which gives it back the descriptor limit the \
                  process was started with, and convert it with tokio's `From` in async code",
    }],
    owners: &[
        (
            "crates/descriptors/",
            "the crate that makes every command a Shikumi process starts",
        ),
        (
            "crates/rust-builder/",
            "a program the build runs, which starts rustc at the limit it was given and \
                     never raises its own, and whose manifest names libc alone",
        ),
        (
            "crates/witness/",
            "the program every derivation starts with, which becomes the unit's own program and \
                     starts none, and which takes no crate but shikumi-closed",
        ),
        (
            "crates/conformance/",
            "a harness that runs Nix and Shikumi as a user does, and never raises its own \
                     limit",
        ),
        (
            "bench/",
            "a harness that runs builds as a user does, and never raises its own limit",
        ),
        (
            "crates/cleanup/",
            "the harnesses' store delete, which runs Nix as a user does, and never raises its \
                     own limit",
        ),
        ("crates/testing/", "what tests share"),
        ("tools/", "the repository's own checks"),
    ],
    tests: Tests::PassedOver,
};

/// the machine's boot and procfs are read once, where a binary starts, and handed to every reader,
/// so none takes the machine's on its own and a test gives its own. `Machine::here` makes both,
/// and `Boot::host` and `Procfs::here` are what it's made of.
pub(crate) const MACHINE: Confinement = Confinement {
    names: &[
        Confined {
            name: Name::Path(b"Machine", b"here"),
            message: "`Machine::here` reads the machine's boot and procfs; take the `Machine` \
                      the binary made in its `main` instead, as every reader does",
        },
        Confined {
            name: Name::Path(b"Boot", b"host"),
            message: "`Boot::host` reads the machine's boot; take the boot of the `Machine` the \
                      binary made in its `main` instead, as every reader does",
        },
        Confined {
            name: Name::Path(b"Procfs", b"here"),
            message: "`Procfs::here` reads the machine's processes; take the procfs of the \
                      `Machine` the binary made in its `main` instead, as every reader does",
        },
    ],
    owners: &[
        (
            "crates/stat/src/host.rs",
            "where the machine's facts are made, which every binary calls once",
        ),
        (
            "crates/cli/src/main.rs",
            "the `shikumi` binary's start, which makes the machine once",
        ),
        (
            "crates/conformance/",
            "a harness that starts the product's parts itself, each as a binary would",
        ),
        (
            "bench/",
            "a harness that measures builds from outside them, as a binary would start them",
        ),
        ("tools/", "the repository's own checks"),
    ],
    tests: Tests::PassedOver,
};

/// every wait Shikumi makes on purpose is made by `shikumi_parallel::sleep` or `pause`, which tell
/// the build's trace where and how long, so a build's timeline names it rather than leaving its
/// time unaccounted. std's and Tokio's sleeps are both a module's `sleep`.
pub(crate) const SLEEPS: Confinement = Confinement {
    names: &[
        Confined {
            name: Name::Path(b"time", b"sleep"),
            message: concat!(
                "`tokio::time::sleep` waits without telling the build's trace; wait with ",
                "`shikumi_parallel::sleep`, in ",
                parallel!(),
                ", which records where and how long for the build's timeline"
            ),
        },
        Confined {
            name: Name::Path(b"thread", b"sleep"),
            message: concat!(
                "`std::thread::sleep` waits without telling the build's trace; wait with ",
                "`shikumi_parallel::pause`, in ",
                parallel!(),
                ", which records where and how long for the build's timeline"
            ),
        },
    ],
    owners: &[
        (
            "crates/parallel/src/",
            "the crate whose sleeps every other one's go through",
        ),
        (
            "crates/stat/src/lib.rs",
            "the stat cache's wait for the coarse clock's tick, inside a blocking job whose own \
                     wait line holds its time",
        ),
        (
            "crates/state/src/database.rs",
            "the busy handler's sleeps, each told to the build as a database wait by the \
                     observer it's opened with",
        ),
        (
            "crates/transport/src/memory.rs",
            "the in-memory store's delays, which tests plant on its operations",
        ),
        (
            "crates/cleanup/",
            "the harnesses' store delete, which waits for the daemon's workers outside any \
                     build",
        ),
        (
            "crates/conformance/",
            "a harness that polls Nix and Shikumi as a user would, outside any build's trace",
        ),
        (
            "bench/",
            "a harness that measures builds from outside them, in no build's trace",
        ),
        ("crates/testing/", "what tests share"),
        ("tools/", "the repository's own checks"),
    ],
    tests: Tests::PassedOver,
};

/// every thread a Shikumi process starts outside its pools is started through
/// `shikumi_parallel::thread`, which names it, records its start, counts it for the readers and
/// leaves it to its owner to join. std's spawn, scope and builder, and Rayon's pool builder, are
/// the ways around it. Rayon's scopes run on the shared pool and start no thread.
pub(crate) const THREADS: Confinement = Confinement {
    names: &[
        Confined {
            name: Name::Path(b"thread", b"spawn"),
            message: "`thread::spawn` starts a thread outside shikumi-parallel, detached from its \
                      owner; start it with `shikumi_parallel::thread::dedicated`, which names, \
                      counts and joins it",
        },
        Confined {
            name: Name::Path(b"thread", b"scope"),
            message: "`thread::scope` opens a scope whose threads start outside shikumi-parallel; \
                      open it with `shikumi_parallel::thread::beside`, whose threads are named \
                      and counted",
        },
        Confined {
            name: Name::Path(b"thread", b"Builder"),
            message: "`thread::Builder` starts a thread outside shikumi-parallel; start it with \
                      `shikumi_parallel::thread::named`, which names, counts and joins it",
        },
        Confined {
            name: Name::Ident(b"ThreadPoolBuilder"),
            message: "a Rayon pool of its own starts threads outside shikumi-parallel; run the \
                      work on the data-parallel pool shikumi-parallel sizes",
        },
    ],
    owners: &[(
        "crates/parallel/src/",
        "the crate every thread outside the pools is started through",
    )],
    tests: Tests::PassedOver,
};

impl Confinement {
    pub(crate) fn applies(&self, path: &str) -> bool {
        rust::applies(path)
            && !(self.tests == Tests::PassedOver && path.contains("/tests/"))
            && !self.owners.iter().any(|&owner| holds(owner, path))
    }

    /// every confined name in the code of `contents`, at its first byte, in order.
    pub(crate) fn check(&self, path: &str, contents: &[u8]) -> Vec<Finding> {
        let tokens = tokens(contents);
        let skipped = match self.tests {
            Tests::Read => Vec::new(),
            Tests::PassedOver => test_modules(contents, &tokens),
        };
        let mut findings = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            if skipped.iter().any(|range| range.contains(&token.at)) {
                continue;
            }
            for confined in self.names {
                if names(contents, &tokens[index..], confined.name) {
                    findings.push(Finding::at(
                        path,
                        Position::of(contents, token.at),
                        confined.message,
                    ));
                }
            }
        }
        findings
    }
}

/// one identifier, or one byte of punctuation, of code.
#[derive(Debug, Clone, Copy)]
struct Token {
    at: usize,
    end: usize,
}

impl Token {
    fn text(self, contents: &[u8]) -> &[u8] {
        &contents[self.at..self.end]
    }

    fn is(self, contents: &[u8], text: &[u8]) -> bool {
        self.text(contents) == text
    }

    fn is_ident(self, contents: &[u8]) -> bool {
        rust::ident_byte(Some(contents[self.at]))
    }
}

/// the code of `contents` as tokens. a comment, a literal or whitespace separates two, and is
/// none.
fn tokens(contents: &[u8]) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    rust::code(contents, |at| {
        let byte = contents[at];
        if byte.is_ascii_whitespace() {
            return;
        }
        if let Some(last) = tokens.last_mut()
            && last.end == at
            && last.is_ident(contents)
            && rust::ident_byte(Some(byte))
        {
            last.end = at + 1;
            return;
        }
        tokens.push(Token { at, end: at + 1 });
    });
    tokens
}

/// whether `from` starts with `name`.
fn names(contents: &[u8], from: &[Token], name: Name) -> bool {
    match name {
        Name::Ident(ident) => from[0].is(contents, ident),
        Name::Path(first, second) => {
            let [head, colon, colon2, next, ..] = from else {
                return false;
            };
            if !head.is(contents, first)
                || !colon.is(contents, b":")
                || !colon2.is(contents, b":")
                || colon.end != colon2.at
            {
                return false;
            }
            if next.is(contents, second) {
                return true;
            }
            next.is(contents, b"{") && group_names(contents, &from[3..], second)
        }
    }
}

/// whether the `use` group opening at `group[0]` names `second` directly under it.
fn group_names(contents: &[u8], group: &[Token], second: &[u8]) -> bool {
    let mut depth = 0usize;
    for (index, token) in group.iter().enumerate() {
        match token.text(contents) {
            b"{" => depth += 1,
            b"}" => {
                depth -= 1;
                if depth == 0 {
                    return false;
                }
            }
            _ if depth == 1
                && token.is(contents, second)
                && matches!(group[index - 1].text(contents), b"{" | b",") =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// the byte ranges of the modules a cfg makes test-only, from their first outer attribute to the
/// module's closing brace. attributes and doc comments may come between the cfg and `mod`. an
/// attribute on anything but a module with a body marks no range. what follows it is product
/// code, and an out-of-line module's code is in its own file.
fn test_modules(contents: &[u8], tokens: &[Token]) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let start = index;
        let mut test_only = false;
        while let Some((attribute, end)) = outer_attribute(contents, &tokens[index..]) {
            test_only |= cfg_is_test_only(contents, attribute);
            index += end;
        }
        if index == start {
            index += 1;
            continue;
        }
        if test_only && let Some(end) = module_body(contents, &tokens[index..]) {
            ranges.push(tokens[start].at..tokens[index + end - 1].end);
            index += end;
        }
    }
    ranges
}

/// the tokens inside the outer attribute `#[...]` that `tokens` starts with, and how many tokens
/// the attribute takes.
fn outer_attribute<'t>(contents: &[u8], tokens: &'t [Token]) -> Option<(&'t [Token], usize)> {
    let [hash, open, ..] = tokens else {
        return None;
    };
    if !hash.is(contents, b"#") || !open.is(contents, b"[") {
        return None;
    }
    let close = closing(contents, &tokens[1..], b"[", b"]")?;
    Some((&tokens[2..1 + close], close + 2))
}

/// the index in `tokens` of the bracket closing the one `tokens` starts with.
fn closing(contents: &[u8], tokens: &[Token], open: &[u8], close: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate() {
        if token.is(contents, open) {
            depth += 1;
        } else if token.is(contents, close) {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

/// whether `attribute` is a `cfg` that holds only under test. that's `test`, an `all` with one
/// such predicate, or an `any` whose every predicate is one.
fn cfg_is_test_only(contents: &[u8], attribute: &[Token]) -> bool {
    match attribute {
        [cfg, open, predicate @ .., close]
            if cfg.is(contents, b"cfg") && open.is(contents, b"(") && close.is(contents, b")") =>
        {
            predicate_is_test_only(contents, predicate)
        }
        _ => false,
    }
}

fn predicate_is_test_only(contents: &[u8], predicate: &[Token]) -> bool {
    match predicate {
        [test] => test.is(contents, b"test"),
        [combinator, open, inner @ .., close]
            if open.is(contents, b"(") && close.is(contents, b")") =>
        {
            let mut each = split_top_level(contents, inner);
            if combinator.is(contents, b"all") {
                each.any(|predicate| predicate_is_test_only(contents, predicate))
            } else if combinator.is(contents, b"any") {
                let each: Vec<&[Token]> = each.collect();
                !each.is_empty()
                    && each
                        .into_iter()
                        .all(|predicate| predicate_is_test_only(contents, predicate))
            } else {
                false
            }
        }
        _ => false,
    }
}

/// the comma-separated predicates of a cfg combinator's list, a trailing comma dropped.
fn split_top_level<'t>(
    contents: &'t [u8],
    inner: &'t [Token],
) -> impl Iterator<Item = &'t [Token]> + 't {
    let mut depth = 0usize;
    inner
        .split(move |token| {
            match token.text(contents) {
                b"(" => depth += 1,
                b")" => depth -= 1,
                b"," if depth == 0 => return true,
                _ => {}
            }
            false
        })
        .filter(|predicate| !predicate.is_empty())
}

/// how many tokens a module with a body takes when `tokens` starts with one, its visibility
/// included.
fn module_body(contents: &[u8], tokens: &[Token]) -> Option<usize> {
    let mut index = 0;
    if tokens.first()?.is(contents, b"pub") {
        index += 1;
        if tokens.get(index)?.is(contents, b"(") {
            index += closing(contents, &tokens[index..], b"(", b")")? + 1;
        }
    }
    let [module, name, open, ..] = tokens.get(index..)? else {
        return None;
    };
    if !module.is(contents, b"mod") || !name.is_ident(contents) || !open.is(contents, b"{") {
        return None;
    }
    let body = index + 2;
    Some(body + closing(contents, &tokens[body..], b"{", b"}")? + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(confinement: &Confinement, source: &str) -> Vec<(usize, usize)> {
        confinement
            .check("crates/a/src/lib.rs", source.as_bytes())
            .into_iter()
            .map(|finding| {
                let position = finding.position().unwrap();
                (position.line, position.column)
            })
            .collect()
    }

    // Tokio's spawner is found however it's reached. that's by its full path, imported and called
    // bare, or as a runtime's or a set's method, in a test module as well.
    #[test]
    fn a_planted_spawner_is_found() {
        let source = "use tokio::task::spawn_blocking;\n\
                      fn a() { tokio::task::spawn_blocking(|| ()); spawn_blocking(f); }\n\
                      fn b(r: &Handle) { r.spawn_blocking(f); set.spawn_blocking(g); }\n\
                      #[cfg(test)]\n\
                      mod tests { fn c() { task::spawn_blocking(h); } }\n";
        assert_eq!(
            found(&BLOCKING, source),
            [(1, 18), (2, 23), (2, 46), (3, 22), (3, 45), (5, 28)]
        );
        let finding = &BLOCKING.check("crates/a/src/lib.rs", source.as_bytes())[0];
        assert!(
            finding.message().contains(parallel!()),
            "the finding doesn't name the wrapper's file: {}",
            finding.message()
        );
    }

    // `tokio::fs` is found however it's reached. that's called by its full path, imported as a
    // module, or named in a `use` group, in a test module as well. its finding names the wrapper.
    #[test]
    fn a_planted_tokio_fs_is_found() {
        let source = "use tokio::fs;\n\
                      use tokio::{io, fs::File};\n\
                      async fn a() { tokio::fs::read(p).await?; }\n\
                      #[cfg(test)]\n\
                      mod tests { async fn b() { tokio::fs::write(p, q).await?; } }\n";
        assert_eq!(found(&BLOCKING, source), [(1, 5), (2, 5), (3, 16), (5, 28)]);
        for finding in BLOCKING.check("crates/a/src/lib.rs", source.as_bytes()) {
            assert!(
                finding.message().contains("shikumi_parallel::blocking")
                    && finding.message().contains(parallel!()),
                "the finding doesn't name the wrapper: {}",
                finding.message()
            );
        }
    }

    // `tokio::process` is found however it's reached. that's a command made or converted by its
    // full path, its types named in a `use` group, or the module imported, in a test module as
    // well. its finding names the wrapper.
    #[test]
    fn a_planted_tokio_process_is_found() {
        let source = "use tokio::process::{Child, Command};\n\
                      use tokio::{io, process};\n\
                      async fn a() { tokio::process::Command::from(c).spawn()?; }\n\
                      #[cfg(test)]\n\
                      mod tests { fn b() { tokio::process::Command::new(p); } }\n";
        assert_eq!(found(&BLOCKING, source), [(1, 5), (2, 5), (3, 16), (5, 22)]);
        for finding in BLOCKING.check("crates/a/src/lib.rs", source.as_bytes()) {
            assert!(
                finding.message().contains("shikumi_parallel::process")
                    && finding.message().contains("crates/parallel/src/process.rs"),
                "the finding doesn't name the wrapper: {}",
                finding.message()
            );
        }
    }

    // the wrappers, the word in a comment or a string, an identifier that only contains it, std's
    // `fs`, Tokio's other modules and a `fs` nested deeper in a group, aren't a start.
    #[test]
    fn the_wrappers_text_and_other_names_are_not_found() {
        let source = "fn a() { shikumi_parallel::start_blocking(f); shikumi_parallel::blocking(g); }\n\
                      fn b() { shikumi_parallel::batch::side_by_side(items, width, h); }\n\
                      // tokio::task::spawn_blocking tokio::fs::read\n\
                      const A: &str = \"spawn_blocking tokio::fs\";\n\
                      fn spawn_blocking_later() {}\n\
                      fn my_spawn_blocking() {}\n\
                      use std::fs;\n\
                      use tokio::{io::{fs}, fsx};\n\
                      fn c() { tokio::fsx(); my_tokio::fs::read(p); tokio::io::stdout(); }\n";
        assert_eq!(found(&BLOCKING, source), []);
    }

    // the wrapper's own sources aren't read. every other Rust file is, the conformance harness,
    // integration tests and the bench among them.
    #[test]
    fn only_the_blocking_owner_is_not_read() {
        assert!(!BLOCKING.applies(parallel!()));
        assert!(!BLOCKING.applies("crates/parallel/src/batch.rs"));
        assert!(BLOCKING.applies("crates/conformance/src/roots.rs"));
        assert!(BLOCKING.applies("crates/parallel/tests/sites.rs"));
        assert!(BLOCKING.applies("crates/engine/src/ingest.rs"));
        assert!(BLOCKING.applies("crates/engine/tests/owned.rs"));
        assert!(BLOCKING.applies("bench/src/bar.rs"));
        assert!(BLOCKING.applies("tools/repo-check/src/main.rs"));
        assert!(!BLOCKING.applies("crates/parallel/Cargo.toml"));
    }

    // std's and Tokio's remover are found however they're reached. that's by their full path,
    // through a module, imported and called bare, or awaited.
    #[test]
    fn a_planted_remover_is_found() {
        let source = "use std::fs::remove_dir_all;\n\
                      fn a() { std::fs::remove_dir_all(\"x\").unwrap(); }\n\
                      fn b() { fs::remove_dir_all(p)?; remove_dir_all(q)?; }\n\
                      async fn c() { tokio::fs::remove_dir_all(r).await?; }\n";
        assert_eq!(
            found(&REMOVAL, source),
            [(1, 14), (2, 19), (3, 14), (3, 34), (4, 27)]
        );
    }

    // the word in a comment or a string, and an identifier that only contains it, isn't a call.
    #[test]
    fn remover_text_and_other_names_are_not_found() {
        let source = "// std::fs::remove_dir_all\n\
                      const A: &str = \"remove_dir_all\";\n\
                      fn remove_dir_all_of_it() {}\n\
                      fn my_remove_dir_all() {}\n";
        assert_eq!(found(&REMOVAL, source), []);
    }

    // only the tree crate is passed over. every other crate is read, the Rust builder's sessions
    // among them.
    #[test]
    fn only_the_tree_crate_is_not_read() {
        assert!(REMOVAL.applies("crates/engine/src/warm.rs"));
        assert!(REMOVAL.applies("bench/src/store.rs"));
        assert!(!REMOVAL.applies("crates/tree/src/lib.rs"));
        assert!(REMOVAL.applies("crates/rust-builder/src/session.rs"));
        assert!(REMOVAL.applies("crates/rust-builder/src/main.rs"));
        assert!(!REMOVAL.applies("crates/engine/Cargo.toml"));
    }

    // a thread started around shikumi-parallel is found however it's named, and the crate's own
    // starts, Rayon's pool scopes, the words in text and test modules aren't.
    #[test]
    fn a_planted_thread_is_found() {
        let source = "fn a() { std::thread::spawn(f); thread::scope(|s| s.spawn(g)); }\n\
                      fn b() { std::thread::Builder::new().spawn(h); }\n\
                      fn c() { rayon::ThreadPoolBuilder::new(); }\n\
                      fn d() { shikumi_parallel::thread::dedicated(\"x\", f); }\n\
                      fn e() { shikumi_parallel::thread::beside(|s| s.start(\"y\", g)); }\n\
                      fn f() { rayon::in_place_scope(|s| s.spawn(|_| ())); }\n\
                      const A: &str = \"thread::spawn\";\n\
                      #[cfg(test)]\n\
                      mod tests { fn g() { std::thread::spawn(h); } }\n";
        assert_eq!(
            found(&THREADS, source),
            [(1, 15), (1, 33), (2, 15), (3, 17)]
        );
    }

    // std's and Tokio's commands are found however they're named. that's by their full path,
    // through a module, or imported and called bare.
    #[test]
    fn a_planted_command_is_found() {
        let source = "fn a() { std::process::Command::new(\"git\"); }\n\
                      fn b() { tokio::process::Command::new(p).spawn(); }\n\
                      fn c() { let mut c = Command::new(q); process::Command::new(r); }\n";
        assert_eq!(found(&SPAWNS, source), [(1, 24), (2, 26), (3, 22), (3, 48)]);
    }

    // a command made through the crate, a conversion from it, the word in text, another type's
    // `new`, and anything in a test module, nested or not, aren't findings.
    #[test]
    fn the_crate_s_commands_text_and_tests_are_not_found() {
        let source = "fn a() { shikumi_descriptors::command(\"git\"); }\n\
                      fn b() { tokio::process::Command::from(c); }\n\
                      // Command::new\n\
                      const A: &str = \"Command::new\";\n\
                      fn c() { MyCommand::new(); Command::newer(); }\n\
                      mod inner {\n\
                          #[cfg(test)]\n\
                          mod tests { fn d() { let e = \"}\"; std::process::Command::new(e); } }\n\
                      }\n\
                      #[cfg(test)]\n\
                      mod tests { fn f() { std::process::Command::new(\"x\"); } }\n";
        assert_eq!(found(&SPAWNS, source), []);
    }

    // a test-only function marks nothing past itself, so a command after it is product code.
    #[test]
    fn a_command_after_a_test_only_function_is_found() {
        let source = "#[cfg(test)]\n\
                      fn helper() {}\n\
                      fn a() { Command::new(\"git\"); }\n";
        assert_eq!(found(&SPAWNS, source), [(3, 10)]);
    }

    // an out-of-line test module has no body here, so the product code below it is read rather
    // than taken for the module's.
    #[test]
    fn a_command_after_an_out_of_line_test_module_is_found() {
        let source = "#[cfg(test)]\n\
                      mod tests;\n\
                      fn a() { Command::new(\"git\"); }\n";
        assert_eq!(found(&SPAWNS, source), [(3, 10)]);
    }

    // a cfg that holds only under test, however it's combined, marks its module, and so does one
    // with other attributes or a doc comment between it and `mod`. a cfg that also holds outside
    // test marks nothing.
    #[test]
    fn every_test_only_module_is_passed_over() {
        let source = "#[cfg(all(test, feature = \"x\"))]\n\
                      mod a { fn f() { Command::new(\"x\"); } }\n\
                      #[cfg(any(test, all(unix, test)))]\n\
                      mod b { fn f() { Command::new(\"x\"); } }\n\
                      #[cfg(test)]\n\
                      #[path = \"c.rs\"]\n\
                      /// the module's doc.\n\
                      pub(crate) mod c { fn f() { Command::new(\"x\"); } }\n\
                      /// the module's doc.\n\
                      #[cfg(test)]\n\
                      mod d { fn f() { Command::new(\"x\"); } }\n\
                      #[cfg(any(test, feature = \"x\"))]\n\
                      mod e { fn f() { Command::new(\"x\"); } }\n\
                      #[cfg(not(test))]\n\
                      mod g { fn f() { Command::new(\"x\"); } }\n";
        assert_eq!(found(&SPAWNS, source), [(13, 18), (15, 18)]);
    }

    // a reader that takes the machine's boot or procfs itself is found, whichever constructor it
    // calls and however it's reached. a test module's isn't, nor a reader given the machine, a
    // word in text, or another type's `here`. the place a binary makes it, the harnesses and the
    // checks may.
    #[test]
    fn a_reader_of_the_machine_is_found() {
        let source = "fn a() { let boot = shikumi_stat::Boot::host(); }\n\
                      fn b() { let procfs = Procfs::here(); }\n\
                      fn c() { let m = shikumi_rust::Machine::here(); }\n\
                      fn d(machine: &Machine) { let boot = machine.boot.clone(); Boot::at(p); }\n\
                      // Boot::host()\n\
                      const A: &str = \"Machine::here\";\n\
                      fn e() { Place::here(); Procfs::nowhere(); }\n\
                      #[cfg(test)]\n\
                      mod tests { fn f() { Boot::host(); } }\n";
        assert_eq!(found(&MACHINE, source), [(1, 35), (2, 23), (3, 32)]);
        assert!(!MACHINE.applies("crates/stat/src/host.rs"));
        assert!(!MACHINE.applies("crates/cli/src/main.rs"));
        assert!(!MACHINE.applies("crates/conformance/src/main.rs"));
        assert!(!MACHINE.applies("bench/src/main.rs"));
        assert!(!MACHINE.applies("crates/rust/tests/build.rs"));
        assert!(MACHINE.applies("crates/rust/src/build.rs"));
        assert!(MACHINE.applies("crates/state/src/database.rs"));
        assert!(MACHINE.applies("crates/registry/src/produce/mod.rs"));
    }

    // a bare sleep is found however it's reached. that's std's or Tokio's by its full path,
    // through its module, or imported alone or in a group. a test module's isn't, nor the traced
    // helpers, a word in text, or another module's `sleep`.
    #[test]
    fn a_bare_sleep_is_found() {
        let source = "use std::thread::sleep;\n\
                      use tokio::time::{Duration, sleep};\n\
                      fn a() { std::thread::sleep(d); thread::sleep(d); }\n\
                      async fn b() { tokio::time::sleep(d).await; time::sleep(d).await; }\n\
                      fn c() { shikumi_parallel::pause(d); shikumi_parallel::sleep(d); }\n\
                      // std::thread::sleep\n\
                      const A: &str = \"tokio::time::sleep\";\n\
                      fn d() { clock::sleep(d); thread::sleeping(); time::sleep_until(t); }\n\
                      #[cfg(test)]\n\
                      mod tests { fn e() { std::thread::sleep(d); } }\n";
        assert_eq!(
            found(&SLEEPS, source),
            [(1, 10), (2, 12), (3, 15), (3, 33), (4, 23), (4, 45)]
        );
        for finding in SLEEPS.check("crates/a/src/lib.rs", source.as_bytes()) {
            assert!(
                finding.message().contains("shikumi_parallel::")
                    && finding.message().contains(parallel!()),
                "the finding doesn't name the traced helper: {}",
                finding.message()
            );
        }
    }

    // the helpers' crate, the harnesses and integration tests aren't read. the engine
    // and the Rust backend are, and the state and stat crates' other files.
    #[test]
    fn only_the_sleep_owners_are_not_read() {
        assert!(!SLEEPS.applies(parallel!()));
        assert!(!SLEEPS.applies("crates/stat/src/lib.rs"));
        assert!(!SLEEPS.applies("crates/state/src/database.rs"));
        assert!(!SLEEPS.applies("crates/conformance/src/probes.rs"));
        assert!(!SLEEPS.applies("bench/src/bar.rs"));
        assert!(!SLEEPS.applies("crates/engine/tests/owned.rs"));
        assert!(SLEEPS.applies("crates/engine/src/reserve.rs"));
        assert!(SLEEPS.applies("crates/state/src/turns.rs"));
        assert!(SLEEPS.applies("crates/rust/src/build.rs"));
        assert!(SLEEPS.applies("crates/stat/src/cache.rs"));
    }

    // the owner, the allowed crates and integration tests aren't read. every other crate is.
    #[test]
    fn only_the_command_owners_are_not_read() {
        assert!(SPAWNS.applies("crates/rust/src/build.rs"));
        assert!(SPAWNS.applies("crates/transport/src/cli/process.rs"));
        assert!(SPAWNS.applies("crates/sandbox/src/linux.rs"));
        assert!(!SPAWNS.applies("crates/descriptors/src/lib.rs"));
        assert!(!SPAWNS.applies("crates/rust-builder/src/main.rs"));
        assert!(!SPAWNS.applies("crates/conformance/src/rust.rs"));
        assert!(!SPAWNS.applies("bench/src/store.rs"));
        assert!(!SPAWNS.applies("crates/engine/tests/owned.rs"));
        assert!(!SPAWNS.applies("crates/engine/Cargo.toml"));
    }
}
