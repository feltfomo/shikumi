//! the repository's own gate checks over its tracked files, and over what a command run inside the
//! gate writes.

mod attributes;
mod confined;
mod errexit;
mod history;
mod length;
mod links;
mod manifests;
mod names;
mod pipes;
mod rust;
mod shell;
mod test_modules;
mod writes;

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read};
use std::process::ExitCode;

/// how every check reads Markdown, so the links check and the history check see the same document.
const MARKDOWN: pulldown_cmark::Options = pulldown_cmark::Options::ENABLE_TABLES
    .union(pulldown_cmark::Options::ENABLE_FOOTNOTES)
    .union(pulldown_cmark::Options::ENABLE_STRIKETHROUGH)
    .union(pulldown_cmark::Options::ENABLE_TASKLISTS);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Links,
    Names,
    /// history markers in the product docs.
    History,
    /// pages and blocks of the product docs past the writing guide's targets, unmarked.
    Length,
    /// attributes that silence a lint in the Rust source.
    Attributes,
    /// pipes into a reader that stops early, under pipefail.
    Pipes,
    /// shell functions called where bash ignores `set -e`, and scripts that drop it in command
    /// substitutions.
    Errexit,
    /// trees removed outside shikumi-tree.
    Removal,
    /// commands made outside shikumi-descriptors.
    Spawns,
    /// blocking jobs started outside shikumi-parallel, by Tokio's spawner or `tokio::fs`.
    Blocking,
    /// sleeps made outside shikumi-parallel's traced ones.
    Sleeps,
    /// threads started outside shikumi-parallel.
    Threads,
    /// the machine's boot or procfs read outside the place a binary makes them.
    Machine,
    /// crate manifests that don't take the workspace's lints.
    Manifests,
    /// test-only modules holding tests under a name other than `tests`.
    TestModules,
    /// prints the digest line for a name to add to the private-name list.
    Digest,
    /// what a command, the workspace's tests, wrote outside the scratch home it's given.
    Writes,
}

/// what a command reads on stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    /// the tracked set on stdin, NUL-separated: the flake check lists its source tree, which is
    /// exactly what Git tracks, and a developer pipes `git ls-files -z`. both run the same code
    /// over the same kind of list.
    TrackedPaths,
    Name,
    /// none on stdin: a watch and a command, as arguments.
    Command,
}

impl Input {
    const ALL: [Self; 3] = [Self::TrackedPaths, Self::Name, Self::Command];

    fn describe(self) -> String {
        match self {
            Self::TrackedPaths => "< NUL-separated tracked paths".to_owned(),
            Self::Name => "< name".to_owned(),
            Self::Command => writes::usage(),
        }
    }
}

impl Command {
    /// every command, in the order the help lists them. the help and the parsing both read this, so
    /// a command can't be parsed without being listed, and a variant left out of it is never
    /// constructed, which the gate's Clippy refuses.
    const ALL: [Self; 17] = [
        Self::Links,
        Self::Names,
        Self::History,
        Self::Length,
        Self::Attributes,
        Self::Pipes,
        Self::Errexit,
        Self::Removal,
        Self::Spawns,
        Self::Blocking,
        Self::Sleeps,
        Self::Threads,
        Self::Machine,
        Self::Manifests,
        Self::TestModules,
        Self::Digest,
        Self::Writes,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Links => "links",
            Self::Names => "names",
            Self::History => "history",
            Self::Length => "length",
            Self::Attributes => "attributes",
            Self::Pipes => "pipes",
            Self::Errexit => "errexit",
            Self::Removal => "removal",
            Self::Spawns => "spawns",
            Self::Blocking => "blocking",
            Self::Sleeps => "sleeps",
            Self::Threads => "threads",
            Self::Machine => "machine",
            Self::Manifests => "manifests",
            Self::TestModules => "test-modules",
            Self::Digest => "digest",
            Self::Writes => "writes",
        }
    }

    const fn input(self) -> Input {
        match self {
            Self::Links
            | Self::Names
            | Self::History
            | Self::Length
            | Self::Attributes
            | Self::Pipes
            | Self::Errexit
            | Self::Removal
            | Self::Spawns
            | Self::Blocking
            | Self::Sleeps
            | Self::Threads
            | Self::Machine
            | Self::Manifests
            | Self::TestModules => Input::TrackedPaths,
            Self::Digest => Input::Name,
            Self::Writes => Input::Command,
        }
    }

    /// the command `args` name, and the arguments after its name, which only a command that
    /// reads its input from its arguments takes.
    fn parse(args: &[String]) -> Option<(Self, &[String])> {
        let (name, rest) = args.split_first()?;
        let command = Self::ALL.into_iter().find(|c| c.name() == name)?;
        match (command.input(), rest) {
            (Input::Command, rest) => Some((command, rest)),
            (Input::TrackedPaths | Input::Name, []) => Some((command, rest)),
            (Input::TrackedPaths | Input::Name, _) => None,
        }
    }
}

/// one usage line per kind of input, naming every command that reads it.
fn usage() -> String {
    let lines: Vec<String> = Input::ALL
        .into_iter()
        .filter_map(|input| {
            let names: Vec<&str> = Command::ALL
                .into_iter()
                .filter(|command| command.input() == input)
                .map(Command::name)
                .collect();
            let commands = match names.as_slice() {
                [] => return None,
                [one] => (*one).to_owned(),
                many => format!("<{}>", many.join("|")),
            };
            Some(format!("repo-check {commands} {}", input.describe()))
        })
        .collect();
    format!("usage: {}", lines.join("\n       "))
}

/// 1-based line and byte column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Position {
    pub(crate) line: usize,
    pub(crate) column: usize,
}

impl Position {
    /// where byte `at` of `contents` is.
    pub(crate) fn of(contents: &[u8], at: usize) -> Self {
        let before = &contents[..at];
        let line = before.iter().filter(|&&byte| byte == b'\n').count() + 1;
        let start = before
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |newline| newline + 1);
        Self {
            line,
            column: at - start + 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    path: String,
    /// `None` when the finding is about the file as a whole.
    position: Option<Position>,
    message: String,
}

impl Finding {
    pub(crate) fn file(path: &str, message: impl Into<String>) -> Self {
        Self {
            path: path.to_owned(),
            position: None,
            message: message.into(),
        }
    }

    pub(crate) fn at(path: &str, position: Position, message: impl Into<String>) -> Self {
        Self {
            path: path.to_owned(),
            position: Some(position),
            message: message.into(),
        }
    }

    pub(crate) fn position(&self) -> Option<Position> {
        self.position
    }

    #[cfg(test)]
    pub(crate) fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.position {
            None => write!(f, "{}: {}", self.path, self.message),
            Some(Position { line, column }) => {
                write!(f, "{}:{line}:{column}: {}", self.path, self.message)
            }
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = Command::parse(&args) else {
        eprintln!("{}", usage());
        return ExitCode::from(2);
    };
    let findings = match command {
        Command::Digest => return digest(),
        Command::Writes => return watched_writes(rest),
        Command::Links => tracked_paths().and_then(|paths| check_links(&paths)),
        Command::Names => tracked_paths().and_then(|paths| {
            let matcher = names::Matcher::protected();
            check_each(
                &paths,
                |_| true,
                |path, contents| names::check(&matcher, path, contents),
            )
        }),
        Command::History => {
            tracked_paths().and_then(|paths| check_each(&paths, history::applies, history::check))
        }
        Command::Length => tracked_paths().and_then(|paths| {
            let mut findings = check_each(&paths, length::applies, length::check)?;
            if !paths.iter().any(|path| path == length::GUIDE) {
                findings.push(Finding::file(
                    length::GUIDE,
                    "isn't tracked, so nothing states the targets the docs-length check holds",
                ));
            }
            Ok(findings)
        }),
        Command::Attributes => {
            tracked_paths().and_then(|paths| check_each(&paths, rust::applies, attributes::check))
        }
        Command::Removal => tracked_paths().and_then(|paths| confine(&paths, confined::REMOVAL)),
        Command::Spawns => tracked_paths().and_then(|paths| confine(&paths, confined::SPAWNS)),
        Command::Blocking => tracked_paths().and_then(|paths| confine(&paths, confined::BLOCKING)),
        Command::Sleeps => tracked_paths().and_then(|paths| confine(&paths, confined::SLEEPS)),
        Command::Threads => tracked_paths().and_then(|paths| confine(&paths, confined::THREADS)),
        Command::Machine => tracked_paths().and_then(|paths| confine(&paths, confined::MACHINE)),
        Command::Manifests => tracked_paths()
            .and_then(|paths| check_each(&paths, manifests::applies, manifests::check)),
        Command::Pipes => {
            tracked_paths().and_then(|paths| check_each(&paths, shell::applies, pipes::check))
        }
        Command::Errexit => tracked_paths().and_then(|paths| check_errexit(&paths)),
        Command::TestModules => tracked_paths().and_then(|paths| check_test_modules(&paths)),
    };
    match findings {
        Ok(findings) if findings.is_empty() => ExitCode::SUCCESS,
        Ok(findings) => {
            for finding in &findings {
                println!("{finding}");
            }
            eprintln!("repo-check: {} findings", findings.len());
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("repo-check: {error}");
            ExitCode::from(2)
        }
    }
}

fn tracked_paths() -> io::Result<Vec<String>> {
    let mut input = Vec::new();
    io::stdin().read_to_end(&mut input)?;
    let mut paths = Vec::new();
    for raw in input.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        let path = String::from_utf8(raw.to_vec()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("tracked path {} isn't UTF-8", String::from_utf8_lossy(raw)),
            )
        })?;
        paths.push(path.strip_prefix("./").map(str::to_owned).unwrap_or(path));
    }
    if paths.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no tracked paths on stdin; a check over nothing would pass vacuously",
        ));
    }
    paths.sort_unstable();
    paths.dedup();
    Ok(paths)
}

/// `check` over every path `applies` takes, read whole, on every core, its findings in the paths'
/// order.
fn check_each(
    paths: &[String],
    applies: impl Fn(&str) -> bool,
    check: impl Fn(&str, &[u8]) -> Vec<Finding> + Sync,
) -> io::Result<Vec<Finding>> {
    let read: Vec<&String> = paths.iter().filter(|path| applies(path)).collect();
    let per_file = parallel_map(&read, |path| {
        let contents = std::fs::read(path)
            .map_err(|e| io::Error::new(e.kind(), format!("reading {path}: {e}")))?;
        Ok(check(path, &contents))
    });
    flatten(per_file)
}

fn confine(paths: &[String], confinement: confined::Confinement) -> io::Result<Vec<Finding>> {
    check_each(
        paths,
        |path| confinement.applies(path),
        |path, contents| confinement.check(path, contents),
    )
}

fn check_errexit(paths: &[String]) -> io::Result<Vec<Finding>> {
    // a sourced script is read only when it's tracked, as everything the checks read is.
    let tracked: std::collections::HashSet<&str> = paths.iter().map(String::as_str).collect();
    let read = |path: &str| {
        tracked
            .contains(path)
            .then(|| std::fs::read(path).ok())
            .flatten()
    };
    let shell = paths
        .iter()
        .filter(|path| shell::applies(path))
        .filter_map(|path| Some((path.as_str(), read(path)?)));
    let libraries = errexit::Libraries::find(shell, &read);
    check_each(paths, shell::applies, |path, contents| {
        let mut findings = errexit::check(path, contents, &read, &libraries);
        findings.extend(errexit::inherited(path, contents));
        findings.sort_by_key(Finding::position);
        findings
    })
}

fn check_test_modules(paths: &[String]) -> io::Result<Vec<Finding>> {
    // a file module is followed only to a tracked file, as everything the checks read is.
    let tracked: std::collections::HashSet<&str> = paths.iter().map(String::as_str).collect();
    let read = |path: &str| {
        tracked
            .contains(path)
            .then(|| std::fs::read(path).ok())
            .flatten()
    };
    check_each(paths, test_modules::applies, |path, contents| {
        test_modules::check(path, contents, &read)
    })
}

fn check_links(paths: &[String]) -> io::Result<Vec<Finding>> {
    let markdown: Vec<String> = paths
        .iter()
        .filter(|p| links::is_markdown(p))
        .cloned()
        .collect();
    let parsed = parallel_map(&markdown, |path| {
        let contents = std::fs::read(path)
            .map_err(|e| io::Error::new(e.kind(), format!("reading {path}: {e}")))?;
        Ok::<_, io::Error>(links::parse(path, &contents))
    });
    let mut pages = HashMap::with_capacity(markdown.len());
    for (path, page) in markdown.iter().zip(parsed) {
        pages.insert(path.as_str(), page?);
    }
    Ok(links::resolve(paths, &pages))
}

fn digest() -> ExitCode {
    let mut word = String::new();
    if let Err(error) = io::stdin().read_line(&mut word) {
        eprintln!("repo-check: reading the name: {error}");
        return ExitCode::from(2);
    }
    let word = word.trim();
    if word.is_empty() || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        eprintln!("repo-check: a name is one run of ASCII letters, since that's what a token is");
        return ExitCode::from(2);
    }
    println!("{}", names::digest_line(word));
    ExitCode::SUCCESS
}

/// runs the watched command `args` give, and fails, naming each path, when it wrote outside its
/// scratch home, or as the command did when it failed.
fn watched_writes(args: &[String]) -> ExitCode {
    let watch = match writes::Watch::parse(args) {
        Ok(watch) => watch,
        Err(error) => {
            eprintln!("repo-check writes: {error}\n{}", usage());
            return ExitCode::from(2);
        }
    };
    let (status, written) = match writes::run(&watch) {
        Ok(ran) => ran,
        Err(error) => {
            eprintln!("repo-check writes: {error}");
            return ExitCode::from(2);
        }
    };
    for path in &written {
        println!(
            "{}: {} by the command, outside the scratch home it was given",
            path.path.display(),
            path.how
        );
    }
    match (status.success(), written.is_empty()) {
        (true, true) => ExitCode::SUCCESS,
        (true, false) => {
            eprintln!(
                "repo-check writes: {} paths written outside the scratch home",
                written.len()
            );
            ExitCode::FAILURE
        }
        (false, _) => {
            eprintln!("repo-check writes: the command failed: {status}");
            ExitCode::FAILURE
        }
    }
}

fn flatten(per_file: Vec<io::Result<Vec<Finding>>>) -> io::Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for result in per_file {
        findings.extend(result?);
    }
    Ok(findings)
}

/// maps `f` over `items` on the data-parallel pool, keeping the input order so the output is
/// deterministic.
fn parallel_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    use shikumi_parallel::rayon::prelude::*;
    items.par_iter().map(&f).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_map_keeps_input_order() {
        let items: Vec<u32> = (0..1000).collect();
        assert_eq!(
            parallel_map(&items, |x| x * 2),
            items.iter().map(|x| x * 2).collect::<Vec<_>>()
        );
        assert!(parallel_map(&[] as &[u32], |x| *x).is_empty());
    }

    #[test]
    fn parses_exactly_one_known_command() {
        let parse = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            Command::parse(&args).map(|(command, rest)| (command, rest.len()))
        };
        assert_eq!(parse(&["links"]), Some((Command::Links, 0)));
        assert_eq!(parse(&["names"]), Some((Command::Names, 0)));
        assert_eq!(parse(&["digest"]), Some((Command::Digest, 0)));
        assert_eq!(parse(&["history"]), Some((Command::History, 0)));
        assert_eq!(parse(&["length"]), Some((Command::Length, 0)));
        assert_eq!(parse(&["attributes"]), Some((Command::Attributes, 0)));
        assert_eq!(parse(&["errexit"]), Some((Command::Errexit, 0)));
        assert_eq!(parse(&["removal"]), Some((Command::Removal, 0)));
        assert_eq!(parse(&["spawns"]), Some((Command::Spawns, 0)));
        assert_eq!(parse(&["blocking"]), Some((Command::Blocking, 0)));
        assert_eq!(parse(&["sleeps"]), Some((Command::Sleeps, 0)));
        assert_eq!(parse(&["threads"]), Some((Command::Threads, 0)));
        assert_eq!(parse(&["machine"]), Some((Command::Machine, 0)));
        assert_eq!(parse(&["manifests"]), Some((Command::Manifests, 0)));
        assert_eq!(parse(&["test-modules"]), Some((Command::TestModules, 0)));
        assert_eq!(parse(&["link"]), None);
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&["links", "names"]), None);
        // the one command that reads its arguments takes the rest of the line.
        assert_eq!(
            parse(&["writes", "--scratch", "s", "--", "true"]),
            Some((Command::Writes, 4))
        );
    }

    // the help is generated from the same table the parsing reads; this holds it to naming every
    // command with what it reads, one line per kind of input.
    #[test]
    fn the_help_names_every_command() {
        let help = usage();
        assert_eq!(
            help,
            "usage: repo-check <links|names|history|length|attributes|pipes|errexit|removal|spawns|blocking|sleeps|threads|machine|manifests|test-modules> \
             < NUL-separated tracked paths\n       \
             repo-check digest < name\n       \
             repo-check writes --scratch <dir> --watch <dir>... [--skip <dir>...] -- <command>..."
        );
        for command in Command::ALL {
            let line = help
                .lines()
                .find(|line| line.ends_with(&command.input().describe()))
                .unwrap_or_else(|| panic!("no help line for {}", command.name()));
            let listed = line
                .split(|c: char| !c.is_ascii_alphabetic() && c != '-')
                .any(|word| word == command.name());
            assert!(
                listed,
                "{} is missing from the help:\n{help}",
                command.name()
            );
            let named = [command.name().to_owned()];
            assert_eq!(
                Command::parse(&named).map(|(command, _)| command),
                Some(command)
            );
        }
    }

    #[test]
    fn whole_file_findings_print_without_a_position() {
        let at = Finding::at("a.md", Position { line: 3, column: 5 }, "bad");
        assert_eq!(at.to_string(), "a.md:3:5: bad");
        assert_eq!(Finding::file("a.md", "bad").to_string(), "a.md: bad");
    }
}
