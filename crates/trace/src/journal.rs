//! a build's additions journal: each store path the build adds, appended as it's recorded, so a
//! build ended before it writes its trace, by a signal, the kernel's OOM killer or a crash, still
//! names what it added for whoever frees the store. JSON lines with a schema, a header first.
//! appends aren't synced: a killed process's writes are the kernel's already, and a machine crash
//! loses the store's own registrations with them.

use std::borrow::Cow;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use shikumi_contract::contract_version;

contract_version!(
    /// the additions journal's version.
    JournalVersion,
    1,
    0
);

/// where the journal's schema is tracked, from the repository's root.
pub const JOURNAL_SCHEMA_PATH: &str = "crates/trace/schema/journal.schema.json";

/// one line of a journal. a writer borrows the path it appends; a reader owns what it reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum JournalLine<'a> {
    /// the first line, and only the first.
    Header { schema_version: JournalVersion },
    /// a store path the build added, as an absolute path.
    Added { path: Cow<'a, str> },
}

pub fn journal_schema() -> Schema {
    schemars::schema_for!(JournalLine<'static>)
}

/// where a build traced to `trace` journals its additions: the trace's path with `.added` after
/// it, so whoever finds a trace, or a build's trace path, finds its journal.
pub fn journal_beside(trace: &Path) -> PathBuf {
    let mut journal = trace.as_os_str().to_owned();
    journal.push(".added");
    journal.into()
}

/// what goes wrong with a journal: an append that failed, or a journal that doesn't read.
#[derive(Debug)]
pub enum JournalError {
    /// an append to the journal at `path` failed, which stopped every append after it.
    Append {
        path: PathBuf,
        error: Arc<io::Error>,
    },
    /// the journal is empty.
    Empty,
    /// the journal's first line isn't its header.
    NoHeader,
    /// a header past the first line, by its line's number from one.
    SecondHeader(usize),
    /// a line, by its number from one, that isn't one a journal holds, short of the last.
    Line {
        line: usize,
        error: serde_json::Error,
    },
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Append { path, error } => write!(f, "writing {}: {error}", path.display()),
            Self::Empty => f.write_str("an empty journal has no header"),
            Self::NoHeader => f.write_str("line 1: a journal starts with its header"),
            Self::SecondHeader(line) => write!(f, "line {line}: a second header"),
            Self::Line { line, error } => write!(f, "line {line}: {error}"),
        }
    }
}

impl std::error::Error for JournalError {}

/// a journal being written, whose appends a failure stops; the first failure is kept for the
/// build to say.
#[derive(Debug)]
pub(crate) struct Journal {
    path: PathBuf,
    written: Mutex<Result<std::fs::File, Arc<io::Error>>>,
}

impl Journal {
    /// creates the journal at `path`, its header written. one already there is a build's that
    /// ended before it wrote its trace, naming store paths it added, so it's refused rather than
    /// written over, saying so.
    pub(crate) fn create(path: &Path) -> io::Result<Self> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(path)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "a build that ended before it wrote its trace left this additions \
                             journal, which names the store paths it added: `shikumi-bench journal \
                             {}` lists them, and once they're freed the journal can go",
                            path.display()
                        ),
                    )
                } else {
                    error
                }
            })?;
        let mut header = Vec::new();
        push_line(
            &mut header,
            &JournalLine::Header {
                schema_version: JournalVersion,
            },
        );
        file.write_all(&header)?;
        Ok(Self {
            path: path.to_owned(),
            written: Mutex::new(Ok(file)),
        })
    }

    /// appends `paths` in one write, so a reader sees each line whole.
    pub(crate) fn append<'a>(&self, paths: impl IntoIterator<Item = &'a String>) {
        let mut lines = Vec::new();
        for path in paths {
            push_line(
                &mut lines,
                &JournalLine::Added {
                    path: Cow::Borrowed(path),
                },
            );
        }
        if lines.is_empty() {
            return;
        }
        let mut written = self
            .written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Ok(file) = written.as_mut()
            && let Err(error) = file.write_all(&lines)
        {
            *written = Err(Arc::new(error));
        }
    }

    /// the first append that failed, if one did.
    pub(crate) fn failure(&self) -> Option<JournalError> {
        let written = self
            .written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let error = written.as_ref().err()?;
        Some(JournalError::Append {
            path: self.path.clone(),
            error: Arc::clone(error),
        })
    }

    /// removes the journal, once the trace that names the same additions is written.
    pub(crate) fn remove(&self) -> io::Result<()> {
        std::fs::remove_file(&self.path)
    }
}

/// `line` written onto the end of `into`, and its newline.
fn push_line(into: &mut Vec<u8>, line: &JournalLine<'_>) {
    serde_json::to_writer(&mut *into, line).expect("a journal line serializes");
    into.push(b'\n');
}

/// the store paths a journal's `text` names, in the order they were added. a last line cut short,
/// as a write the kill interrupted leaves it, is left out; any other line that isn't one is an
/// error naming its number.
pub fn read_journal(text: &str) -> Result<Vec<String>, JournalError> {
    let mut lines = text.split_inclusive('\n').enumerate().peekable();
    match lines.next() {
        Some((_, first)) => match serde_json::from_str::<JournalLine<'_>>(first.trim_end()) {
            Ok(JournalLine::Header { .. }) => {}
            _ => return Err(JournalError::NoHeader),
        },
        None => return Err(JournalError::Empty),
    }
    let mut paths = Vec::new();
    while let Some((index, text)) = lines.next() {
        let cut_short = lines.peek().is_none() && !text.ends_with('\n');
        match serde_json::from_str::<JournalLine<'_>>(text.trim_end()) {
            Ok(JournalLine::Added { path }) => paths.push(path.into_owned()),
            Ok(JournalLine::Header { .. }) => return Err(JournalError::SecondHeader(index + 1)),
            Err(_) if cut_short => {}
            Err(error) => {
                return Err(JournalError::Line {
                    line: index + 1,
                    error,
                });
            }
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    // a build killed before it wrote its trace leaves its journal, which names what it added; the
    // next build at the same trace path doesn't overwrite it, and its refusal says what the file
    // is and what reads it, so whoever ran the build can free those paths.
    #[test]
    fn a_journal_left_behind_is_refused_by_name() {
        let directory = tempfile::tempdir().unwrap();
        let path = journal_beside(&directory.path().join("trace.jsonl"));
        let left = Journal::create(&path).unwrap();
        left.append(&["/nix/store/aaaa-one".to_owned()]);
        drop(left);
        let refused = Journal::create(&path).unwrap_err();
        let said = refused.to_string();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert!(
            said.contains("shikumi-bench journal") && said.contains("ended before"),
            "{said}"
        );
        assert!(std::fs::read_to_string(&path).unwrap().contains("aaaa-one"));
    }

    const JOURNAL: &str = "SHIKUMI_TEST_JOURNAL";
    const ADDED: [&str; 2] = ["/nix/store/aaaa-one", "/nix/store/bbbb-two"];

    // a build killed with SIGKILL after it added two paths, before it wrote its trace, leaves a
    // journal naming both: the child is this test binary, run as the ignored test below.
    #[test]
    fn a_build_killed_outright_names_what_it_added() {
        let directory = tempfile::tempdir().unwrap();
        let journal = journal_beside(&directory.path().join("trace.jsonl"));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "journal::tests::adds_then_hangs",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env(JOURNAL, &journal)
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        // the child says it has added both by writing its marker beside the journal.
        let marker = journal.with_extension("both");
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the child never added"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let text = std::fs::read_to_string(&journal).unwrap_or_default();
        assert_eq!(read_journal(&text).unwrap(), ADDED.map(str::to_owned));
    }

    #[test]
    #[ignore = "run as the child of a_build_killed_outright_names_what_it_added"]
    fn adds_then_hangs() {
        let journal = std::path::PathBuf::from(std::env::var_os(JOURNAL).unwrap());
        let trace = crate::Trace::start();
        trace.journal_to(&journal).unwrap();
        trace.added([ADDED[0].to_owned()]);
        trace.added([ADDED[1].to_owned()]);
        std::fs::write(journal.with_extension("both"), b"").unwrap();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }

    // a line cut short at the end, as a kill mid-write leaves it, is left out; one cut short in
    // the middle, a second header, or no header is an error naming its line.
    #[test]
    fn a_journal_reads_back_its_whole_lines() {
        let text = |line: JournalLine<'_>| {
            let mut text = Vec::new();
            push_line(&mut text, &line);
            String::from_utf8(text).unwrap()
        };
        let header = text(JournalLine::Header {
            schema_version: JournalVersion,
        });
        let added = |path: &'static str| {
            text(JournalLine::Added {
                path: Cow::Borrowed(path),
            })
        };
        let whole = format!("{header}{}{}", added("/nix/store/a"), added("/nix/store/b"));
        let cut = format!("{whole}{{\"kind\":\"added\",\"pa");
        assert_eq!(
            read_journal(&cut).unwrap(),
            ["/nix/store/a", "/nix/store/b"]
        );
        assert!(matches!(
            read_journal(&format!("{header}{{\"kind\"\n{}", added("/x"))),
            Err(JournalError::Line { line: 2, .. })
        ));
        assert!(matches!(
            read_journal(&format!("{whole}{header}")),
            Err(JournalError::SecondHeader(4))
        ));
        assert!(matches!(
            read_journal(&added("/x")),
            Err(JournalError::NoHeader)
        ));
        assert!(matches!(read_journal(""), Err(JournalError::Empty)));
    }
}
