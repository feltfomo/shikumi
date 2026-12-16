//! what a unit of a package read of its source, in the words the engine's source-reads index
//! keeps: a compile's files from rustc's dep-info, and a build script run's declared files and
//! directories, or its package's files when it declared none. which reads a unit has, and why, is
//! in docs/architecture/rust-sources.md, under What a unit is built from, and in rust-backend.md
//! beside it, under Build scripts.

use shikumi_derivation::Sha256;
use shikumi_rust_builder::{Directive, normalize, read_source_reads};

use crate::source::{Entry, Files};

/// one thing a unit read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Read {
    /// a file or a symlink, as it was.
    File { path: String, entry: Entry },
    /// every file under a directory, by a digest of them: a declared directory, or a script's
    /// whole package when it declared nothing.
    Directory { path: String, files: Sha256 },
    /// a path declared and not there.
    Missing { path: String },
}

/// each kind of read, as its line in a record starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Executable,
    Symlink,
    Directory,
    Missing,
}

impl Kind {
    const ALL: [Self; 5] = [
        Self::File,
        Self::Executable,
        Self::Symlink,
        Self::Directory,
        Self::Missing,
    ];

    fn word(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Executable => "executable",
            Self::Symlink => "symlink",
            Self::Directory => "directory",
            Self::Missing => "missing",
        }
    }
}

impl Read {
    fn fields(&self) -> (Kind, &str, String) {
        match self {
            Self::File {
                path,
                entry: Entry::File { digest, executable },
            } => (
                if *executable {
                    Kind::Executable
                } else {
                    Kind::File
                },
                path,
                digest.to_hex(),
            ),
            Self::File {
                path,
                entry: Entry::Symlink { target },
            } => (Kind::Symlink, path, target.clone()),
            Self::Directory { path, files } => (Kind::Directory, path, files.to_hex()),
            Self::Missing { path } => (Kind::Missing, path, String::new()),
        }
    }

    /// whether what `files` holds now is what was read.
    fn holds(&self, files: &Files) -> bool {
        match self {
            Self::File { path, entry } => files.get(path) == Some(entry),
            Self::Directory { path, files: was } => listing(files, path) == *was,
            // a run whose declared path was missing is never up to date, as Cargo reruns such a
            // script on every build (Cargo 1.99.0 and 1.100.0 `StaleItem::MissingFile`,
            // `src/compiler/fingerprint/mod.rs`).
            Self::Missing { .. } => false,
        }
    }

    fn line(&self) -> String {
        let (kind, path, value) = self.fields();
        format!("{}\t{path}\t{value}\n", kind.word())
    }
}

/// `reads` as a record holds them: a line each, sorted, its kind, path and value tab-separated.
/// none when a path holds a tab or a line break, which no line could carry.
pub(crate) fn render(reads: &[Read]) -> Option<String> {
    let mut lines = Vec::with_capacity(reads.len());
    for read in reads {
        let (_, path, value) = read.fields();
        if [path, value.as_str()]
            .iter()
            .any(|text| text.contains(['\t', '\n']))
        {
            return None;
        }
        lines.push(read.line());
    }
    lines.sort_unstable();
    lines.dedup();
    Some(lines.concat())
}

/// reads what [`render`] wrote; none for a record this version doesn't read.
pub(crate) fn parse(text: &str) -> Option<Vec<Read>> {
    text.lines()
        .map(|line| {
            let mut fields = line.splitn(3, '\t');
            let (word, path, value) = (fields.next()?, fields.next()?, fields.next()?);
            let kind = Kind::ALL.into_iter().find(|kind| kind.word() == word)?;
            let path = path.to_owned();
            let digest = || Sha256::parse_hex(value).ok();
            Some(match kind {
                Kind::File | Kind::Executable => Read::File {
                    path,
                    entry: Entry::File {
                        digest: digest()?,
                        executable: kind == Kind::Executable,
                    },
                },
                Kind::Symlink => Read::File {
                    path,
                    entry: Entry::Symlink {
                        target: value.to_owned(),
                    },
                },
                Kind::Directory => Read::Directory {
                    path,
                    files: digest()?,
                },
                Kind::Missing => Read::Missing { path },
            })
        })
        .collect()
}

/// whether every read of a record holds against `files`.
pub(crate) fn hold(text: &str, files: &Files) -> bool {
    parse(text).is_some_and(|reads| reads.iter().all(|read| read.holds(files)))
}

/// a digest of every file under `prefix`, as it is in `files`.
fn listing(files: &Files, prefix: &str) -> Sha256 {
    let mut text = String::new();
    for (path, entry) in files.under(prefix) {
        let read = Read::File {
            path: path.to_owned(),
            entry: entry.clone(),
        };
        text.push_str(&read.line());
    }
    Sha256::digest(text.as_bytes())
}

/// how many symlinks in a row a read follows inside the source before it gives up.
const SYMLINKS: usize = 8;

/// a file read at `path`, and whatever its symlinks lead to inside the source, which rustc read
/// through them and dep-info doesn't name.
fn file(path: &str, files: &Files, reads: &mut Vec<Read>) {
    let mut path = path.to_owned();
    for _ in 0..SYMLINKS {
        match files.get(&path) {
            Some(entry @ Entry::Symlink { target }) => {
                let directory = std::path::Path::new(&path)
                    .parent()
                    .unwrap_or(std::path::Path::new(""));
                let next = normalize(&directory.join(target));
                reads.push(Read::File {
                    path: path.clone(),
                    entry: entry.clone(),
                });
                path = next.to_string_lossy().into_owned();
            }
            Some(entry) => {
                reads.push(Read::File {
                    path,
                    entry: entry.clone(),
                });
                return;
            }
            None => {
                reads.push(Read::Missing { path });
                return;
            }
        }
    }
}

/// what a compile read: every file of its source its dep-info names, as `files` has it. none when
/// it read something its source can't name, which the builder writes as an absolute path, since
/// its output then depends on more than the files it read.
pub(crate) fn compiled(source_reads: &str, files: &Files) -> Option<Vec<Read>> {
    let mut reads = Vec::new();
    for path in read_source_reads(source_reads) {
        if path.starts_with('/') {
            return None;
        }
        file(path, files, &mut reads);
    }
    Some(reads)
}

/// what a build script run read, by its recorded `directives`, for a package at `package` inside
/// its source. a declared path outside the source, such as a system header's, isn't one a unit
/// can read, so it decides nothing. a declared variable isn't a read: whatever value the run sees
/// is in its action, which the run's key holds.
pub(crate) fn ran(directives: &[Directive], package: &str, files: &Files) -> Vec<Read> {
    let mut reads = Vec::new();
    let mut declared = false;
    for directive in directives {
        match directive {
            Directive::RerunIfChanged(path) => {
                declared = true;
                if std::path::Path::new(path).is_absolute() {
                    continue;
                }
                let path = normalize(&std::path::Path::new(package).join(path));
                if path.starts_with("..") {
                    continue;
                }
                let path = path.to_string_lossy().into_owned();
                if files.get(&path).is_some() {
                    file(&path, files, &mut reads);
                } else if files.under(&path).next().is_some() {
                    let listed = listing(files, &path);
                    reads.push(Read::Directory {
                        path,
                        files: listed,
                    });
                } else {
                    reads.push(Read::Missing { path });
                }
            }
            Directive::RerunIfEnvChanged(_) => declared = true,
            _ => {}
        }
    }
    if !declared {
        reads.push(Read::Directory {
            path: package.to_owned(),
            files: listing(files, package),
        });
    }
    reads
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(entries: &[(&str, &str)]) -> Files {
        entries
            .iter()
            .map(|(path, contents)| {
                (
                    (*path).to_owned(),
                    match contents.strip_prefix("->") {
                        Some(target) => Entry::Symlink {
                            target: target.to_owned(),
                        },
                        None => Entry::File {
                            digest: Sha256::digest(contents.as_bytes()),
                            executable: false,
                        },
                    },
                )
            })
            .collect()
    }

    #[test]
    fn a_record_reads_back_as_written_and_holds_until_a_read_file_changes() {
        let before = files(&[
            ("a/src/lib.rs", "1"),
            ("a/src/link.rs", "->real.rs"),
            ("a/src/real.rs", "2"),
            ("a/README.md", "r"),
        ]);
        let reads = compiled("a/src/lib.rs\na/src/link.rs\n", &before).unwrap();
        let text = render(&reads).unwrap();
        assert_eq!(parse(&text).map(|reads| reads.len()), Some(3));
        assert!(hold(&text, &before));
        let readme = files(&[
            ("a/src/lib.rs", "1"),
            ("a/src/link.rs", "->real.rs"),
            ("a/src/real.rs", "2"),
            ("a/README.md", "edited"),
        ]);
        assert!(
            hold(&text, &readme),
            "a file nothing read decided the record"
        );
        let through_the_link = files(&[
            ("a/src/lib.rs", "1"),
            ("a/src/link.rs", "->real.rs"),
            ("a/src/real.rs", "edited"),
        ]);
        assert!(
            !hold(&text, &through_the_link),
            "a file read through a symlink was missed"
        );
        assert_eq!(
            compiled("a/src/lib.rs\n/nix/store/abc-a-source\n", &before),
            None,
            "a compile that read what its source can't name was recorded"
        );
    }

    // every kind of read is written as its word and read back as it was.
    #[test]
    fn every_kind_reads_back_as_written() {
        let digest = Sha256::digest(b"x");
        let reads = vec![
            Read::File {
                path: "a".to_owned(),
                entry: Entry::File {
                    digest,
                    executable: false,
                },
            },
            Read::File {
                path: "b".to_owned(),
                entry: Entry::File {
                    digest,
                    executable: true,
                },
            },
            Read::File {
                path: "c".to_owned(),
                entry: Entry::Symlink {
                    target: "a".to_owned(),
                },
            },
            Read::Directory {
                path: "d".to_owned(),
                files: digest,
            },
            Read::Missing {
                path: "e".to_owned(),
            },
        ];
        let kinds: Vec<Kind> = reads.iter().map(|read| read.fields().0).collect();
        assert_eq!(kinds, Kind::ALL, "a kind of read has no example here");
        let mut read = parse(&render(&reads).unwrap()).unwrap();
        let mut written = reads;
        read.sort_by_key(Read::line);
        written.sort_by_key(Read::line);
        assert_eq!(read, written);
    }

    // Cargo's rule for a run: its declared files and directories when it printed any `rerun-if`
    // line, its package's files when it printed none, and a declared path that's missing never
    // holds.
    #[test]
    fn a_run_reads_what_it_declared_or_its_whole_package() {
        let source = files(&[
            ("a/build.rs", "b"),
            ("a/src/lib.rs", "1"),
            ("a/proto/x.proto", "x"),
            ("shared/y.proto", "y"),
        ]);
        let declared = [
            Directive::RerunIfChanged("build.rs".to_owned()),
            Directive::RerunIfChanged("proto".to_owned()),
            Directive::RerunIfChanged("../shared/y.proto".to_owned()),
            Directive::RerunIfChanged("/usr/include/z.h".to_owned()),
            Directive::RerunIfEnvChanged("PROTOC".to_owned()),
        ];
        let text = render(&ran(&declared, "a", &source)).unwrap();
        let edited = |path: &str| -> Files {
            source
                .under("")
                .map(|(p, e)| {
                    let entry = if p == path {
                        Entry::File {
                            digest: Sha256::digest(b"edited"),
                            executable: false,
                        }
                    } else {
                        e.clone()
                    };
                    (p.to_owned(), entry)
                })
                .collect()
        };
        assert!(hold(&text, &source));
        assert!(
            hold(&text, &edited("a/src/lib.rs")),
            "an undeclared file reran the script"
        );
        for declared in ["a/build.rs", "a/proto/x.proto", "shared/y.proto"] {
            assert!(
                !hold(&text, &edited(declared)),
                "{declared} didn't rerun the script"
            );
        }
        let text = render(&ran(&[], "a", &source)).unwrap();
        assert!(!hold(&text, &edited("a/src/lib.rs")));
        assert!(hold(&text, &edited("shared/y.proto")));
        let variables_only = render(&ran(
            &[Directive::RerunIfEnvChanged("PROTOC".to_owned())],
            "a",
            &source,
        ))
        .unwrap();
        assert!(
            hold(&variables_only, &edited("a/src/lib.rs")),
            "a script that declared only a variable reran on a file"
        );
        let missing = ran(
            &[Directive::RerunIfChanged("gone.txt".to_owned())],
            "a",
            &source,
        );
        assert!(
            !hold(&render(&missing).unwrap(), &source),
            "a missing path held"
        );
    }
}
