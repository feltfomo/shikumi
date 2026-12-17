//! the compiler runs the per-unit comparison reads. each is the line `rustc-timer` writes as a run
//! of the rustc it stands in for ends, read back from either tool's stderr. this file also says
//! which unit each run was for. it cuts away what differs between two tools' command lines and
//! environments for the same unit for reasons other than the unit.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// what starts each line `rustc-timer` writes. what follows it is a [`RustcRun`] as JSON. it isn't
/// `{`, so the Rust builder (crates/rust-builder/src/main.rs, its rustc message loop) and Cargo
/// 1.99.0 and 1.100.0 (`on_stderr_line_inner` in src/cargo/core/compiler/mod.rs) each pass the line
/// through as text rather than reading it as rustc's JSON.
pub const MARK: &str = "shikumi-bench rustc ran: ";

/// one run of rustc as the timer saw it from outside: its arguments and the environment it was
/// given, its wall time on the monotonic clock, and the user and system CPU `wait4` gave back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustcRun {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub start_ns: u64,
    pub wall_ns: u64,
    pub user_ns: u64,
    pub system_ns: u64,
    /// the exit code, or none for a run a signal ended.
    pub code: Option<i32>,
}

/// a unit as both tools name it on rustc's command line and in its environment, which joins one
/// tool's run with the other's: a fused pair is one rustc process under either tool.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Unit {
    pub name: String,
    /// `CARGO_PKG_NAME`, which both tools give rustc. it tells apart crates of one name, such as
    /// every package's `build_script_build`. none where a run wasn't given it.
    pub package: Option<String>,
    /// `CARGO_PKG_VERSION`, which both tools give rustc. none where a run wasn't given it.
    pub version: Option<String>,
    pub types: Vec<String>,
    pub test: bool,
    /// which build of the crate this is, where a build makes more than one. it's a digest of its
    /// features and of the builds it links, as [`joined_units`] reads them. it's empty from
    /// [`RustcRun::unit`], which sees one run alone.
    pub variant: String,
}

impl Unit {
    /// the unit without its variant, as one run alone names it.
    pub fn base(&self) -> Self {
        Self {
            variant: String::new(),
            ..self.clone()
        }
    }
}

impl std::fmt::Display for Unit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)?;
        if let Some(package) = self
            .package
            .as_ref()
            .filter(|package| package.replace('-', "_") != self.name)
        {
            write!(f, " ({package})")?;
        }
        write!(
            f,
            " {} [{}]{}",
            self.version.as_deref().unwrap_or("(no version)"),
            self.types.join(","),
            if self.test { " test" } else { "" }
        )?;
        if !self.variant.is_empty() {
            write!(f, " ~{}", self.variant)?;
        }
        Ok(())
    }
}

/// each of one build's runs as the unit it was for, with its variant. the variant is a digest of
/// its features and, through each `--extern`, of the build of each crate it links. so two builds
/// of one crate with other features, or linking other builds of a dependency, are two units. the
/// same build is the same unit under either tool.
///
/// a run links the run that made what an `--extern` names:
/// - under Cargo 1.99.0 and 1.100.0, the one whose `-C extra-filename` is in the file's name.
/// - under Shikumi, the one whose `out` is the extern's directory with `-codegen` for `-metadata`.
///
/// an extern no run made, such as the sysroot's, counts by its crate's name alone.
pub fn joined_units(runs: &[RustcRun]) -> Vec<Option<Unit>> {
    let mut made: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (index, run) in runs.iter().enumerate() {
        for id in run.makes() {
            made.insert(id, index);
        }
    }
    let mut digests: Vec<Option<String>> = vec![None; runs.len()];
    (0..runs.len())
        .map(|index| {
            let mut unit = runs[index].unit()?;
            unit.variant = digest(runs, &made, &mut digests, index)[..8].to_owned();
            Some(unit)
        })
        .collect()
}

/// the digest of run `index`'s build: its unit, its features and its links' digests, sorted.
fn digest(
    runs: &[RustcRun],
    made: &std::collections::HashMap<String, usize>,
    digests: &mut Vec<Option<String>>,
    index: usize,
) -> String {
    if let Some(done) = &digests[index] {
        return done.clone();
    }
    let run = &runs[index];
    let mut parts: Vec<String> = run
        .links()
        .into_iter()
        .map(
            |(crate_name, ids)| match ids.iter().find_map(|id| made.get(id)).copied() {
                Some(linked) if linked != index => digest(runs, made, digests, linked),
                _ => crate_name,
            },
        )
        .collect();
    parts.sort();
    let base = run.unit().map(|unit| unit.to_string()).unwrap_or_default();
    let text = format!("{base}|{}|{}", run.features().join(","), parts.join(","));
    let done: String = <sha2::Sha256 as sha2::Digest>::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    digests[index] = Some(done.clone());
    done
}

impl RustcRun {
    /// the line the timer writes for the run.
    pub fn line(&self) -> String {
        format!(
            "{MARK}{}",
            serde_json::to_string(self).expect("a run serializes")
        )
    }

    /// its user and system CPU together.
    pub fn cpu_ns(&self) -> u64 {
        self.user_ns.saturating_add(self.system_ns)
    }

    /// the unit the run was for, or none for a run that names no crate, such as `rustc -vV`, or
    /// a build script's probe.
    pub fn unit(&self) -> Option<Unit> {
        let (mut name, mut types, mut test) = (None, Vec::new(), false);
        for (flag, value) in flags(&self.args) {
            match (flag, value) {
                ("--crate-name", Some(value)) => name = Some(value.to_owned()),
                ("--crate-type", Some(value)) => types.extend(value.split(',').map(str::to_owned)),
                // a build script's probe compiles from stdin, under a name it makes up each
                // build: no unit of the workspace's.
                ("-", None) => return None,
                ("--test", None) => test = true,
                _ => {}
            }
        }
        types.sort();
        let given = |variable: &str| {
            self.env
                .iter()
                .find(|(name, _)| name == variable)
                .map(|(_, value)| value.clone())
        };
        Some(Unit {
            name: name?,
            package: given("CARGO_PKG_NAME"),
            version: given("CARGO_PKG_VERSION"),
            types,
            test,
            variant: String::new(),
        })
    }

    /// the features the run was given, as `--cfg feature="..."`, sorted.
    pub fn features(&self) -> Vec<String> {
        let mut features: Vec<String> = flags(&self.args)
            .filter_map(|(flag, value)| match (flag, value) {
                ("--cfg", Some(value)) => value.strip_prefix("feature=").map(str::to_owned),
                _ => None,
            })
            .collect();
        features.sort();
        features
    }

    /// the names the build's output goes by in the other runs' `--extern`s: Cargo's
    /// `<crate>-<extra-filename>`, and Shikumi's output's name with its store hash and its
    /// `-codegen` cut.
    fn makes(&self) -> Vec<String> {
        let mut ids = Vec::new();
        let name = self.unit().map(|unit| unit.name);
        for (flag, value) in flags(&self.args) {
            if let ("-C", Some(value)) = (flag, value)
                && let (Some(extra), Some(name)) = (value.strip_prefix("extra-filename="), &name)
            {
                ids.push(format!("{name}{extra}"));
            }
        }
        if let Some((_, out)) = self.env.iter().find(|(name, _)| name == "out") {
            let file = named(out);
            let without_hash = file.split_once('-').map_or(file, |(_, rest)| rest);
            ids.push(without_hash.replacen("-codegen", "", 1));
        }
        ids
    }

    /// each crate the run links through an `--extern`, with the names its file could have been
    /// made under: Cargo's file name without `lib` and its extension, and Shikumi's directory name
    /// without its `.shikumi-` and its `-metadata` or `-codegen`.
    fn links(&self) -> Vec<(String, Vec<String>)> {
        flags(&self.args)
            .filter_map(|(flag, value)| match (flag, value) {
                ("--extern", Some(value)) => {
                    let (crate_name, path) = value.split_once('=')?;
                    let file = named(path);
                    let cargo = file
                        .strip_prefix("lib")
                        .and_then(|stem| stem.rsplit_once('.'))
                        .map(|(stem, _)| stem.to_owned());
                    let directory = path.rsplit('/').nth(1).unwrap_or("");
                    let shikumi = directory.strip_prefix(".shikumi-").map(|rest| {
                        rest.replacen("-metadata", "", 1)
                            .replacen("-codegen", "", 1)
                    });
                    Some((
                        crate_name.to_owned(),
                        cargo.into_iter().chain(shikumi).collect(),
                    ))
                }
                _ => None,
            })
            // Cargo names a binary's own package's library twice. a link is one link.
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// the run's arguments with what differs only by where each tool keeps things cut away:
    /// a path to its file's name, `-L` to its kind, `--extern` to its crate's name, and the
    /// metadata hashes, the incremental directory, `--out-dir` and `--remap-path-prefix` to their
    /// flags alone. each flag stays with its value, as one entry, sorted, since the tools give
    /// them in different orders.
    pub fn normalized_args(&self) -> Vec<String> {
        let out: Vec<String> = flags(&self.args)
            .map(|(flag, value)| match (flag, value) {
                ("--extern", Some(value)) => {
                    format!("--extern {}", value.split('=').next().unwrap_or(value))
                }
                ("-L", Some(value)) => match value.split_once('=') {
                    Some((kind, _)) => format!("-L {kind}"),
                    None => "-L".to_owned(),
                },
                ("--out-dir" | "--remap-path-prefix" | "--sysroot" | "-o", Some(_)) => {
                    flag.to_owned()
                }
                ("-C" | "-Z", Some(value)) => format!("{flag} {}", codegen(value)),
                ("--emit", Some(value)) => format!("--emit {}", emitted(value)),
                (flag, Some(value)) => format!("{flag} {}", named(value)),
                (flag, None) => named(flag).to_owned(),
            })
            .collect();
        let mut out = without_defaults(out);
        out.sort();
        out
    }

    /// the run's environment, each value a path is cut to its file's name, by name, and each
    /// variable that says where the package is as the package it names.
    pub fn normalized_env(&self) -> BTreeMap<String, String> {
        let get = |wanted: &str| {
            self.env
                .iter()
                .find(|(name, _)| name == wanted)
                .map_or("", |(_, value)| value.as_str())
        };
        let package = format!("{} {}", get("CARGO_PKG_NAME"), get("CARGO_PKG_VERSION"));
        self.env
            .iter()
            .map(|(name, value)| {
                let value = if LOCATING.contains(&name.as_str()) {
                    package.clone()
                } else {
                    named(value).to_owned()
                };
                (name.clone(), value)
            })
            .collect()
    }
}

/// the variables that say where a package's files are, which name the same package from a store
/// path under Shikumi and from a checkout or registry directory under Cargo.
const LOCATING: &[&str] = &["CARGO_MANIFEST_DIR", "CARGO_MANIFEST_PATH"];

/// normalized `-C` arguments with each that says what rustc would do without it left out, so a tool
/// that spells a default out reads the same as one that doesn't. rustc 1.99.0's and 1.100.0's
/// defaults, from `src/doc/rustc/src/codegen-options/index.md` and
/// `compiler/rustc_session/src/config.rs` (`cg.debug_assertions.unwrap_or(opt_level ==
/// OptLevel::No)`): `opt-level` is 0, `-O` is `opt-level=3`, debug assertions are on exactly at
/// opt-level 0, and overflow checks follow debug assertions. a switch's value is on unless it's
/// `n`, `no`, `off` or `false`.
fn without_defaults(args: Vec<String>) -> Vec<String> {
    fn setting(arg: &str) -> Option<(&str, &str)> {
        let value = arg.strip_prefix("-C ")?;
        Some(value.split_once('=').unwrap_or((value, "")))
    }
    let last = |key: &str| {
        args.iter()
            .rev()
            .filter_map(|arg| setting(arg))
            .find(|(found, _)| *found == key)
            .map(|(_, value)| value)
    };
    let on = |value: &str| !matches!(value, "n" | "no" | "off" | "false");
    let unoptimized = if args.iter().any(|arg| arg == "-O") {
        false
    } else {
        last("opt-level").is_none_or(|level| level == "0")
    };
    let assertions = last("debug-assertions").map_or(unoptimized, on);
    args.iter()
        .filter(|arg| match setting(arg) {
            Some(("opt-level", level)) => level != "0",
            Some(("debug-assertions", value)) => on(value) != unoptimized,
            Some(("overflow-checks", value)) => on(value) != assertions,
            _ => true,
        })
        .cloned()
        .collect()
}

/// rustc's options that take a value as the next argument when it isn't joined by `=`.
const TAKES_VALUE: &[&str] = &[
    "--crate-name",
    "--crate-type",
    "--extern",
    "--out-dir",
    "--remap-path-prefix",
    "--emit",
    "--check-cfg",
    "--cfg",
    "--edition",
    "--error-format",
    "--json",
    "--cap-lints",
    "--target",
    "--sysroot",
    "--explain",
    "-o",
    "-L",
    "-C",
    "-Z",
    "-l",
];

/// `args` as each option and its value, however the tool spelled them: `--name value`,
/// `--name=value`, and the short `-Cvalue`, `-Lvalue`, `-Zvalue` and `-lvalue` alike. an argument
/// that isn't an option, such as the source file, is a flag with no value.
fn flags(args: &[String]) -> impl Iterator<Item = (&str, Option<&str>)> {
    let mut args = args.iter().map(String::as_str);
    std::iter::from_fn(move || {
        let arg = args.next()?;
        if let Some((flag, value)) = arg
            .split_once('=')
            .filter(|(flag, _)| flag.starts_with("--"))
        {
            return Some((flag, Some(value)));
        }
        if TAKES_VALUE.contains(&arg) {
            return Some((arg, args.next()));
        }
        for short in ["-C", "-L", "-Z", "-l"] {
            if let Some(value) = arg.strip_prefix(short).filter(|value| !value.is_empty()) {
                return Some((short, Some(value)));
            }
        }
        Some((arg, None))
    })
}

/// a `-C` or `-Z` value: the metadata hashes and the incremental directory to their keys alone,
/// and any path in it to its file's name.
fn codegen(value: &str) -> String {
    match value.split_once('=') {
        Some((key @ ("metadata" | "extra-filename" | "incremental"), _)) => key.to_owned(),
        Some((key, value)) => format!("{key}={}", named(value)),
        None => value.to_owned(),
    }
}

/// an `--emit` list, each kind without the path it's written to.
fn emitted(value: &str) -> String {
    value
        .split(',')
        .map(|kind| kind.split('=').next().unwrap_or(kind))
        .collect::<Vec<_>>()
        .join(",")
}

/// a path cut to its file's name, and anything else as it is.
fn named(value: &str) -> &str {
    if value.contains('/') {
        value.rsplit('/').next().unwrap_or(value)
    } else {
        value
    }
}

/// the `rustc.real` beside the timer, found by `started`, the path it was started as. both tools
/// start rustc by an absolute path, and the owned sandbox gives no `/proc/self/exe` for
/// `current_exe` to read. `current_exe` is asked only where it was started by a bare name.
pub fn real_rustc(
    started: Option<std::ffi::OsString>,
    current_exe: impl FnOnce() -> Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    let started = std::path::PathBuf::from(started?);
    let this = if started.is_absolute() {
        started
    } else {
        current_exe()?
    };
    Some(this.with_file_name("rustc.real"))
}

/// every run the timer wrote in `stderr`, a build's, in the order it wrote them. a marked line
/// that doesn't read is refused with its text, since a run left out would read as a unit the tool
/// never built.
pub fn runs(stderr: &str) -> Result<Vec<RustcRun>, String> {
    stderr
        .lines()
        .filter_map(|line| line.strip_prefix(MARK))
        .map(|json| {
            serde_json::from_str(json)
                .map_err(|error| format!("a timer line doesn't read: {error}: {json}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> RustcRun {
        RustcRun {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env: vec![("CARGO_PKG_VERSION".to_owned(), "0.1.0".to_owned())],
            start_ns: 1,
            wall_ns: 2,
            user_ns: 3,
            system_ns: 4,
            code: Some(0),
        }
    }

    // a run's line reads back from among rustc's and the tools' own lines, in order, and a marked
    // line that doesn't read is refused, never left out.
    #[test]
    fn a_timer_line_reads_back_from_a_build_s_stderr() {
        let (a, b) = (run(&["--crate-name", "a"]), run(&["--crate-name", "b"]));
        let stderr = format!(
            "   Compiling a v0.1.0\n{}\nwarning: unused\n{}\n",
            a.line(),
            b.line()
        );
        assert_eq!(runs(&stderr), Ok(vec![a, b]));
        assert!(runs(&format!("{MARK}{{not json")).is_err());
    }

    // a unit is its crate's name, its version, its types and whether it's a test, whatever order
    // the tool gave them in. a run that names no crate is no unit's.
    #[test]
    fn a_run_s_unit_is_read_from_its_command_line_and_version() {
        let lib = run(&[
            "--crate-type",
            "rlib",
            "--crate-name",
            "a",
            "-C",
            "metadata=0123",
        ]);
        assert_eq!(
            lib.unit(),
            Some(Unit {
                name: "a".to_owned(),
                package: None,
                version: Some("0.1.0".to_owned()),
                types: vec!["rlib".to_owned()],
                test: false,
                variant: String::new(),
            })
        );
        assert!(
            run(&["--test", "--crate-name", "a"])
                .unit()
                .is_some_and(|unit| unit.test)
        );
        assert_eq!(run(&["-vV"]).unit(), None);
    }

    // in the owned sandbox `current_exe` reads nothing, and the timer started by its absolute path
    // still finds the real rustc beside it. started by a bare name, it asks `current_exe`.
    #[test]
    fn the_timer_finds_the_real_rustc_beside_the_path_it_was_started_as() {
        let in_sandbox = || None;
        assert_eq!(
            real_rustc(Some("/t/rustc/bin/rustc".into()), in_sandbox),
            Some(std::path::PathBuf::from("/t/rustc/bin/rustc.real"))
        );
        assert_eq!(
            real_rustc(Some("rustc".into()), || Some("/u/bin/rustc".into())),
            Some(std::path::PathBuf::from("/u/bin/rustc.real"))
        );
    }

    // every package's build script is the crate `build_script_build`: two packages at one
    // version are two units by their package's name, as jj's were.
    #[test]
    fn two_packages_build_scripts_are_two_units() {
        let script = |package: &str| {
            let mut made = run(&["--crate-name", "build_script_build", "--crate-type", "bin"]);
            made.env
                .push(("CARGO_PKG_NAME".to_owned(), package.to_owned()));
            made
        };
        assert_ne!(script("serde").unit(), script("libc").unit());
    }

    // a build script's probe compiles from stdin under a name of its own each build, as autocfg
    // 1.5.1's do (`new_crate_name`). it's no unit of the workspace's, as `rustc -vV` isn't.
    #[test]
    fn a_probe_compiled_from_stdin_is_no_unit() {
        let probe = run(&["--crate-name", "autocfg_1a2b_0", "--crate-type=lib", "-"]);
        assert_eq!(probe.unit(), None);
    }

    // Cargo names a binary's own package's library twice among its externs, and Shikumi once:
    // a link is one link however often a tool repeats it, so both join as one build.
    #[test]
    fn a_link_repeated_by_one_tool_is_one_link() {
        let lib = |out: &str, extra: &str| {
            let mut made = run(&["--crate-name", "a", "--crate-type", "lib", "-C", extra]);
            if !out.is_empty() {
                made.env.push(("out".to_owned(), out.to_owned()));
            }
            made
        };
        let cargo = [
            lib("", "extra-filename=-aa"),
            run(&[
                "--crate-name",
                "b",
                "--extern",
                "a=/w/target/debug/deps/liba-aa.rlib",
                "--extern",
                "a=/w/target/debug/deps/liba-aa.rlib",
            ]),
        ];
        let shikumi = [
            lib("/nix/store/h-a-0.1.0-codegen", "debuginfo=2"),
            run(&[
                "--crate-name",
                "b",
                "--extern=a=/nix/store/.shikumi-a-0.1.0-codegen/liba.rlib",
            ]),
        ];
        assert_eq!(joined_units(&cargo)[1], joined_units(&shikumi)[1]);
    }

    // Shikumi's builder joins an option to its value with `=` and Cargo gives them apart: the two
    // spellings of one command line are one unit with the same arguments.
    #[test]
    fn an_option_joined_to_its_value_reads_as_one_given_apart() {
        let joined = run(&[
            "--crate-name",
            "a",
            "--crate-type=lib",
            "-Cmetadata=aaaa",
            "-Cdebuginfo=2",
            "--remap-path-prefix=/build/source=.",
            "-Ldependency=/nix/store/x/lib",
        ]);
        let apart = run(&[
            "--crate-name",
            "a",
            "--crate-type",
            "lib",
            "-C",
            "metadata=bbbb",
            "-C",
            "debuginfo=2",
            "--remap-path-prefix",
            "/w=.",
            "-L",
            "dependency=/w/target/debug/deps",
        ]);
        assert_eq!(joined.unit(), apart.unit());
        assert_eq!(joined.unit().unwrap().types, ["lib"]);
        assert_eq!(joined.normalized_args(), apart.normalized_args());
    }

    // the same unit under two tools differs by where each keeps its files and by its hashes. cut
    // to names, those agree, and a flag that really differs still shows.
    #[test]
    fn two_tools_runs_of_one_unit_agree_but_for_what_really_differs() {
        let cargo = run(&[
            "--crate-name",
            "a",
            "--edition=2021",
            "/home/u/ws/a/src/lib.rs",
            "-C",
            "metadata=aaaa",
            "-C",
            "extra-filename=-aaaa",
            "-C",
            "incremental=/home/u/ws/target/debug/incremental",
            "--out-dir",
            "/home/u/ws/target/debug/deps",
            "-L",
            "dependency=/home/u/ws/target/debug/deps",
            "--extern",
            "b=/home/u/ws/target/debug/deps/libb-aaaa.rlib",
            "--emit=dep-info,metadata,link",
            "-C",
            "opt-level=2",
        ]);
        let shikumi = run(&[
            "--crate-name",
            "a",
            "--edition=2021",
            "/build/src/lib.rs",
            "-C",
            "metadata=bbbb",
            "-C",
            "extra-filename=-bbbb",
            "--out-dir",
            "/build/out",
            "-L",
            "dependency=/nix/store/x-b/lib",
            "--extern",
            "b=/nix/store/x-b/lib/libb-bbbb.rlib",
            "--emit=dep-info,metadata,link",
            "-C",
            "opt-level=1",
            "--remap-path-prefix",
            "/build=/src",
        ]);
        let (c, s) = (cargo.normalized_args(), shikumi.normalized_args());
        let only = |a: &[String], b: &[String]| -> Vec<String> {
            a.iter().filter(|x| !b.contains(x)).cloned().collect()
        };
        assert_eq!(only(&c, &s), ["-C incremental", "-C opt-level=2"]);
        assert_eq!(only(&s, &c), ["--remap-path-prefix", "-C opt-level=1"]);
    }
}
