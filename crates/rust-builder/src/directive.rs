//! the instructions a build script prints, as Cargo 1.99.0 and 1.100.0 reads them
//! (`BuildOutput::parse` in `src/compiler/custom_build.rs`), and the file a build script run
//! records them in. one table, [`KEYS`], says what each of Cargo's keys is, and one, [`RECORDED`],
//! what each directive is called in the file; parsing, the old syntax's reserved keys, rendering
//! and reading all read them.

use std::fmt;

/// which of a package's targets a link argument applies to (Cargo 1.99.0 and 1.100.0
/// `LinkArgTarget::applies_to`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    All,
    Cdylib,
    Bins,
    Bin(String),
    Tests,
    Benches,
    Examples,
}

/// one instruction that reaches a compile, a link or a dependent's build script, or that says
/// what decides whether the run is done again: the backend reads a run's `rerun-if` lines back to
/// know what the run depends on, as Cargo does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Directive {
    Cfg(String),
    CheckCfg(String),
    Env(String, String),
    LinkLib(String),
    LinkSearch(String),
    LinkArg(LinkTarget, String),
    /// a key a dependent's build script reads as `DEP_<LINKS>_<KEY>`.
    Metadata(String, String),
    /// a file or directory, relative to the package's directory, whose change reruns the script.
    RerunIfChanged(String),
    /// an environment variable whose change reruns the script.
    RerunIfEnvChanged(String),
}

/// a line a build script printed that Cargo would have failed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectiveError(pub String);

impl fmt::Display for DirectiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DirectiveError {}

/// what a build script's output says besides its directives.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub directives: Vec<Directive>,
    pub warnings: Vec<String>,
    /// `cargo::error` lines, each failing the run once the script has exited.
    pub errors: Vec<String>,
}

/// what a key's value is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Cfg,
    CheckCfg,
    Env,
    LinkLib,
    LinkSearch,
    /// `-l` and `-L` flags, nothing else.
    Flags,
    LinkArg(Target),
    /// `BIN=ARG`, a link argument for one binary.
    LinkArgBin,
    Metadata,
    Warning,
    Error,
    RerunIfChanged,
    RerunIfEnvChanged,
}

/// the targets a link-argument key names, without a binary's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    All,
    Cdylib,
    Bins,
    Tests,
    Benches,
    Examples,
}

impl Target {
    fn link_target(self) -> LinkTarget {
        match self {
            Self::All => LinkTarget::All,
            Self::Cdylib => LinkTarget::Cdylib,
            Self::Bins => LinkTarget::Bins,
            Self::Tests => LinkTarget::Tests,
            Self::Benches => LinkTarget::Benches,
            Self::Examples => LinkTarget::Examples,
        }
    }
}

/// a key Cargo reads: its name, whether the old `cargo:` syntax keeps it as itself rather than as
/// metadata (Cargo 1.99.0 and 1.100.0 `RESERVED_PREFIXES`), and what its value is.
struct Key {
    name: &'static str,
    old_syntax: bool,
    shape: Shape,
}

const KEYS: [Key; 19] = [
    Key {
        name: "rustc-flags",
        old_syntax: true,
        shape: Shape::Flags,
    },
    Key {
        name: "rustc-link-lib",
        old_syntax: true,
        shape: Shape::LinkLib,
    },
    Key {
        name: "rustc-link-search",
        old_syntax: true,
        shape: Shape::LinkSearch,
    },
    Key {
        name: "rustc-link-arg-cdylib",
        old_syntax: true,
        shape: Shape::LinkArg(Target::Cdylib),
    },
    Key {
        name: "rustc-cdylib-link-arg",
        old_syntax: true,
        shape: Shape::LinkArg(Target::Cdylib),
    },
    Key {
        name: "rustc-link-arg-bins",
        old_syntax: true,
        shape: Shape::LinkArg(Target::Bins),
    },
    Key {
        name: "rustc-link-arg-bin",
        old_syntax: true,
        shape: Shape::LinkArgBin,
    },
    Key {
        name: "rustc-link-arg-tests",
        old_syntax: true,
        shape: Shape::LinkArg(Target::Tests),
    },
    Key {
        name: "rustc-link-arg-benches",
        old_syntax: true,
        shape: Shape::LinkArg(Target::Benches),
    },
    Key {
        name: "rustc-link-arg-examples",
        old_syntax: true,
        shape: Shape::LinkArg(Target::Examples),
    },
    Key {
        name: "rustc-link-arg",
        old_syntax: true,
        shape: Shape::LinkArg(Target::All),
    },
    Key {
        name: "rustc-cfg",
        old_syntax: true,
        shape: Shape::Cfg,
    },
    Key {
        name: "rustc-check-cfg",
        old_syntax: true,
        shape: Shape::CheckCfg,
    },
    Key {
        name: "rustc-env",
        old_syntax: true,
        shape: Shape::Env,
    },
    Key {
        name: "warning",
        old_syntax: true,
        shape: Shape::Warning,
    },
    Key {
        name: "rerun-if-changed",
        old_syntax: true,
        shape: Shape::RerunIfChanged,
    },
    Key {
        name: "rerun-if-env-changed",
        old_syntax: true,
        shape: Shape::RerunIfEnvChanged,
    },
    Key {
        name: "metadata",
        old_syntax: false,
        shape: Shape::Metadata,
    },
    Key {
        name: "error",
        old_syntax: false,
        shape: Shape::Error,
    },
];

/// what each directive is called in the recorded file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recorded {
    Cfg,
    CheckCfg,
    Env,
    LinkLib,
    LinkSearch,
    LinkArg,
    Metadata,
    RerunIfChanged,
    RerunIfEnvChanged,
}

const RECORDED: [(Recorded, &str); 9] = [
    (Recorded::Cfg, "cfg"),
    (Recorded::CheckCfg, "check-cfg"),
    (Recorded::Env, "env"),
    (Recorded::LinkLib, "link-lib"),
    (Recorded::LinkSearch, "link-search"),
    (Recorded::LinkArg, "link-arg"),
    (Recorded::Metadata, "metadata"),
    (Recorded::RerunIfChanged, "rerun-if-changed"),
    (Recorded::RerunIfEnvChanged, "rerun-if-env-changed"),
];

/// what a link target is called in the recorded file; a binary's is `bin:` and its name.
const TARGETS: [(Target, &str); 6] = [
    (Target::All, "all"),
    (Target::Cdylib, "cdylib"),
    (Target::Bins, "bins"),
    (Target::Tests, "tests"),
    (Target::Benches, "benches"),
    (Target::Examples, "examples"),
];
const BIN: &str = "bin:";

fn pair(key: &str, value: &str) -> Result<(String, String), DirectiveError> {
    value
        .split_once('=')
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .ok_or_else(|| DirectiveError(format!("`{key}={value}` from the build script has no `=`")))
}

/// reads a build script's stdout. lines that aren't directives are the script's own business.
pub fn parse(stdout: &str) -> Result<Parsed, DirectiveError> {
    let mut parsed = Parsed::default();
    for line in stdout.lines() {
        let line = line.trim();
        let (key, value) = if let Some(rest) = line.strip_prefix("cargo::") {
            let (name, value) = rest.split_once('=').ok_or_else(|| {
                DirectiveError(format!(
                    "the build script printed `{line}`, which has no `=`"
                ))
            })?;
            let key = KEYS.iter().find(|key| key.name == name).ok_or_else(|| {
                DirectiveError(format!(
                    "the build script printed `cargo::{name}`, which Cargo doesn't know"
                ))
            })?;
            (key, value)
        } else if let Some(rest) = line.strip_prefix("cargo:") {
            let Some((name, value)) = rest.split_once('=') else {
                continue;
            };
            match KEYS.iter().find(|key| key.old_syntax && key.name == name) {
                Some(key) => (key, value),
                // any other key in the old syntax is metadata for dependents.
                None => {
                    parsed.directives.push(Directive::Metadata(
                        name.to_owned(),
                        value.trim_end().to_owned(),
                    ));
                    continue;
                }
            }
        } else {
            continue;
        };
        let value = value.trim_end();
        let directive = match key.shape {
            Shape::Cfg => Directive::Cfg(value.to_owned()),
            Shape::CheckCfg => Directive::CheckCfg(value.to_owned()),
            Shape::Env => {
                let (name, value) = pair(key.name, value)?;
                if name == "RUSTC_BOOTSTRAP" {
                    return Err(DirectiveError(
                        "the build script set RUSTC_BOOTSTRAP, which never reaches a crate built through Shikumi".to_owned(),
                    ));
                }
                Directive::Env(name, value)
            }
            Shape::LinkLib => Directive::LinkLib(value.to_owned()),
            Shape::LinkSearch => Directive::LinkSearch(value.to_owned()),
            Shape::Flags => {
                flags(value, &mut parsed.directives)?;
                continue;
            }
            Shape::LinkArg(target) => Directive::LinkArg(target.link_target(), value.to_owned()),
            Shape::LinkArgBin => {
                let (bin, argument) = pair(key.name, value)?;
                Directive::LinkArg(LinkTarget::Bin(bin), argument)
            }
            Shape::Metadata => {
                let (name, value) = pair(key.name, value)?;
                Directive::Metadata(name, value)
            }
            Shape::Warning => {
                parsed.warnings.push(value.to_owned());
                continue;
            }
            Shape::Error => {
                parsed.errors.push(value.to_owned());
                continue;
            }
            Shape::RerunIfChanged => Directive::RerunIfChanged(value.to_owned()),
            Shape::RerunIfEnvChanged => Directive::RerunIfEnvChanged(value.to_owned()),
        };
        parsed.directives.push(directive);
    }
    Ok(parsed)
}

/// `rustc-flags`, which may hold only `-l` and `-L`, with or without a space before the value.
fn flags(value: &str, out: &mut Vec<Directive>) -> Result<(), DirectiveError> {
    let mut words = value.split_whitespace();
    while let Some(word) = words.next() {
        let (flag, rest) = word.split_at(word.len().min(2));
        let argument = if rest.is_empty() {
            words.next().map(str::to_owned)
        } else {
            Some(rest.to_owned())
        };
        let Some(argument) = argument else {
            return Err(DirectiveError(format!(
                "`rustc-flags={value}` ends without an argument for {flag}"
            )));
        };
        out.push(match flag {
            "-l" => Directive::LinkLib(argument),
            "-L" => Directive::LinkSearch(argument),
            _ => {
                return Err(DirectiveError(format!(
                    "`rustc-flags={value}` holds {flag}, and only -l and -L are allowed"
                )));
            }
        });
    }
    Ok(())
}

impl Directive {
    fn recorded(&self) -> (Recorded, String) {
        match self {
            Self::Cfg(value) => (Recorded::Cfg, value.clone()),
            Self::CheckCfg(value) => (Recorded::CheckCfg, value.clone()),
            Self::Env(name, value) => (Recorded::Env, format!("{name}={value}")),
            Self::LinkLib(value) => (Recorded::LinkLib, value.clone()),
            Self::LinkSearch(value) => (Recorded::LinkSearch, value.clone()),
            Self::LinkArg(target, value) => {
                let target = match target {
                    LinkTarget::Bin(name) => format!("{BIN}{name}"),
                    other => TARGETS
                        .iter()
                        .find(|(t, _)| t.link_target() == *other)
                        .map(|(_, word)| (*word).to_owned())
                        .expect("every link target but a binary has a word"),
                };
                (Recorded::LinkArg, format!("{target}\t{value}"))
            }
            Self::Metadata(name, value) => (Recorded::Metadata, format!("{name}={value}")),
            Self::RerunIfChanged(path) => (Recorded::RerunIfChanged, path.clone()),
            Self::RerunIfEnvChanged(name) => (Recorded::RerunIfEnvChanged, name.clone()),
        }
    }
}

/// directives as the recorded file holds them: a word, a tab and the value, one a line. a value
/// holds no newline, since each came from one line of the script's output.
pub fn render(directives: &[Directive]) -> String {
    let mut out = String::new();
    for directive in directives {
        let (recorded, value) = directive.recorded();
        let word = RECORDED
            .iter()
            .find(|(r, _)| *r == recorded)
            .map(|(_, word)| *word)
            .expect("every directive has a recorded word");
        out.push_str(word);
        out.push('\t');
        out.push_str(&value);
        out.push('\n');
    }
    out
}

/// reads what [`render`] wrote, with [`crate::OUT_TOKEN`] put back as `out`, the path the output
/// is at.
pub fn read(text: &str, out: &str) -> Result<Vec<Directive>, DirectiveError> {
    text.lines()
        .map(|line| {
            let line = line.replace(crate::OUT_TOKEN, out);
            let bad = || DirectiveError(format!("a recorded directive reads `{line}`"));
            let (word, value) = line.split_once('\t').ok_or_else(bad)?;
            let recorded = RECORDED
                .iter()
                .find(|(_, w)| *w == word)
                .map(|(r, _)| *r)
                .ok_or_else(bad)?;
            let named = || pair(word, value).map_err(|_| bad());
            Ok(match recorded {
                Recorded::Cfg => Directive::Cfg(value.to_owned()),
                Recorded::CheckCfg => Directive::CheckCfg(value.to_owned()),
                Recorded::Env => {
                    let (name, value) = named()?;
                    Directive::Env(name, value)
                }
                Recorded::LinkLib => Directive::LinkLib(value.to_owned()),
                Recorded::RerunIfChanged => Directive::RerunIfChanged(value.to_owned()),
                Recorded::RerunIfEnvChanged => Directive::RerunIfEnvChanged(value.to_owned()),
                Recorded::LinkSearch => Directive::LinkSearch(value.to_owned()),
                Recorded::Metadata => {
                    let (name, value) = named()?;
                    Directive::Metadata(name, value)
                }
                Recorded::LinkArg => {
                    let (target, value) = value.split_once('\t').ok_or_else(bad)?;
                    let target = match target.strip_prefix(BIN) {
                        Some(name) => LinkTarget::Bin(name.to_owned()),
                        None => TARGETS
                            .iter()
                            .find(|(_, w)| *w == target)
                            .map(|(t, _)| t.link_target())
                            .ok_or_else(bad)?,
                    };
                    Directive::LinkArg(target, value.to_owned())
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a value each shape of key reads, and what it reads as.
    fn sample(key: &Key) -> (&'static str, Option<Directive>) {
        match key.shape {
            Shape::Cfg => ("x", Some(Directive::Cfg("x".to_owned()))),
            Shape::CheckCfg => ("cfg(x)", Some(Directive::CheckCfg("cfg(x)".to_owned()))),
            Shape::Env => (
                "A=b=c",
                Some(Directive::Env("A".to_owned(), "b=c".to_owned())),
            ),
            Shape::LinkLib => ("z", Some(Directive::LinkLib("z".to_owned()))),
            Shape::LinkSearch => (
                "native=/x",
                Some(Directive::LinkSearch("native=/x".to_owned())),
            ),
            Shape::Flags => ("-lz", Some(Directive::LinkLib("z".to_owned()))),
            Shape::LinkArg(target) => (
                "-s",
                Some(Directive::LinkArg(target.link_target(), "-s".to_owned())),
            ),
            Shape::LinkArgBin => (
                "tool=-s",
                Some(Directive::LinkArg(
                    LinkTarget::Bin("tool".to_owned()),
                    "-s".to_owned(),
                )),
            ),
            Shape::Metadata => (
                "k=v",
                Some(Directive::Metadata("k".to_owned(), "v".to_owned())),
            ),
            Shape::RerunIfChanged => (
                "build.rs",
                Some(Directive::RerunIfChanged("build.rs".to_owned())),
            ),
            Shape::RerunIfEnvChanged => (
                "PROTOC",
                Some(Directive::RerunIfEnvChanged("PROTOC".to_owned())),
            ),
            Shape::Warning | Shape::Error => ("note", None),
        }
    }

    // every key Cargo reads parses in the new syntax, and in the old one exactly when Cargo keeps
    // it as itself; whatever reaches a unit is recorded and read back as it was.
    #[test]
    fn every_key_parses_records_and_reads_back() {
        for key in &KEYS {
            let (value, expected) = sample(key);
            let parsed = parse(&format!("cargo::{}={value}\n", key.name)).unwrap();
            assert_eq!(
                parsed.directives.first(),
                expected.as_ref(),
                "cargo::{}",
                key.name
            );
            let old = parse(&format!("cargo:{}={value}\n", key.name)).unwrap();
            if key.old_syntax {
                assert_eq!(old.directives, parsed.directives, "cargo:{}", key.name);
            } else {
                assert_eq!(
                    old.directives,
                    vec![Directive::Metadata(key.name.to_owned(), value.to_owned())],
                    "cargo:{} isn't metadata",
                    key.name
                );
            }
            let read = read(&render(&parsed.directives), "/out").unwrap();
            assert_eq!(read, parsed.directives, "{} didn't read back", key.name);
        }
        assert!(parse("cargo::made-up=1\n").is_err());
        assert!(parse("cargo::rustc-env=RUSTC_BOOTSTRAP=1\n").is_err());
        assert!(parse("cargo:rustc-flags=-O\n").is_err());
    }

    #[test]
    fn a_recorded_directive_takes_its_run_s_path_back() {
        let directives = vec![Directive::LinkSearch(format!(
            "native={}/out",
            crate::OUT_TOKEN
        ))];
        assert_eq!(
            read(&render(&directives), "/nix/store/abc-run").unwrap(),
            vec![Directive::LinkSearch(
                "native=/nix/store/abc-run/out".to_owned()
            )]
        );
    }
}
