//! the plain-Cargo baseline every other candidate is compared against, and the isolated Cargo
//! command every Cargo build of the bench runs.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use shikumi_contract::Text;
use shikumi_sandbox::count::Counts;
use shikumi_trace::Trace;

use crate::measure::{Measurement, run_measured};
use crate::record::{
    Candidate, Cpu, Fixture, Identity, Machine, Outcome, Record, RecordParts, RunIdentity,
    Scenario, Selection, unmet,
};
use crate::steps::{self, Step};
use shikumi_fixtures::rust_workspace::{Edits, RustWorkspace};

#[derive(Debug, Clone)]
pub struct BaselineConfig {
    pub workspace: RustWorkspace,
    pub iterations: u32,
    /// where fixtures are generated and built. each run gets its own subdirectory, removed when the
    /// run's scenarios finish.
    pub work_dir: PathBuf,
    pub cargo: PathBuf,
    /// which targets Cargo builds, with the command `shikumi build` plans the same selection from.
    pub selection: Selection,
    pub machine: Machine,
    pub run: RunIdentity,
}

#[derive(Debug)]
pub enum BaselineError {
    Io {
        context: String,
        source: io::Error,
    },
    Build {
        scenario: Scenario,
        stderr: String,
    },
    Unexpected {
        scenario: Scenario,
        detail: String,
    },
    /// a Cargo config above the work directory sets what would change the build.
    Refused {
        config: PathBuf,
        key: String,
    },
    /// a measured build whose record breaks the record's own rules.
    Record {
        scenario: Scenario,
        detail: String,
    },
}

impl fmt::Display for BaselineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Build { scenario, stderr } => {
                write!(f, "cargo failed in the {scenario:?} scenario:\n{stderr}")
            }
            Self::Unexpected { scenario, detail } => f.write_str(&unmet(*scenario, detail)),
            Self::Refused { config, key } => write!(
                f,
                "{} sets {key}, which would configure the baseline's Cargo",
                config.display()
            ),
            Self::Record { scenario, detail } => {
                write!(f, "the {scenario:?} scenario's record is invalid: {detail}")
            }
        }
    }
}

impl std::error::Error for BaselineError {}

fn io_error(context: impl Into<String>) -> impl FnOnce(io::Error) -> BaselineError {
    move |source| BaselineError::Io {
        context: context.into(),
        source,
    }
}

/// all a Cargo row takes from the environment the bench was started in: where its programs are, a
/// home and a temporary directory. everything else Cargo or rustc reads is set by the row or left
/// unset, so a build is the same whoever starts the bench. a redirected target directory, extra
/// flags, a profile, another rustc or a wrapper would each make the baseline something else
/// without the record saying so. a session's own variables would reach every rustc Cargo runs,
/// which the per-unit comparison then reads as a difference between the tools.
const KEPT_ENV: &[&str] = &["PATH", "HOME", "TMPDIR"];

/// the same for configuration files.
///
/// - the user's own is left out by giving Cargo a home of its own.
/// - the target directory is overridden.
/// - an ancestor of the work directory, or the home, whose Cargo config sets what can't be
///   overridden, such as rustflags, a wrapper or a profile, is refused before anything is written.
/// - the workspace's own configs apply, rustflags included, as they do to Shikumi's side, which
///   refuses rustflags from outside the repository.
/// - a config that replaces sources or names a linker, as the Nix build sandbox's does, is allowed.
///
/// a wrapper isn't overridden with `--config`. an empty `build.rustc-wrapper`, the one value that
/// would clear an ancestor's, turns off Cargo's cache of `rustc -vV`. every build would then pay
/// probes plain Cargo doesn't (Cargo 1.99.0 and 1.100.0, src/util/rustc.rs, `Cache::load`).
#[derive(Debug, Clone)]
pub struct Isolation {
    /// what a build takes from the environment the bench was started in.
    launched: Vec<(OsString, OsString)>,
    /// the Cargo home every build shares, when the fixture brings one: a checkout's, which holds
    /// the registry crates it resolves offline. without one, each build directory has its own.
    home: Option<PathBuf>,
    /// the rustc every build is given as `RUSTC`: the one beside the Shikumi build it's measured
    /// against. without one, as in the baseline, Cargo finds rustc on the stated `PATH` as it
    /// would for a user.
    rustc: Option<PathBuf>,
}

impl Isolation {
    /// a home's Cargo config is held to the same rules as one above the work directory, since
    /// every build reads it.
    pub fn new(
        work_dir: &Path,
        home: Option<&Path>,
        launching: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, BaselineError> {
        refuse_configs(work_dir)?;
        if let Some(home) = home {
            refuse_config_in(home)?;
        }
        Ok(Self {
            launched: launching
                .into_iter()
                .filter(|(name, _)| KEPT_ENV.iter().any(|kept| name == kept))
                .collect(),
            home: home.map(Path::to_owned),
            rustc: None,
        })
    }

    /// these rules for Cargo beside a Shikumi build: every build given `tools`' rustc as `RUSTC`.
    pub(crate) fn with_tools(self, tools: &CargoTools) -> Self {
        Self {
            rustc: Some(tools.rustc.clone()),
            ..self
        }
    }

    /// gives `command` these rules, starting its environment afresh, so whatever else a row sets
    /// goes after.
    fn apply(&self, command: &mut Command, dir: &Path) {
        let home = self.home.clone().unwrap_or_else(|| dir.join(".cargo-home"));
        command
            .env_clear()
            .envs(self.launched.iter().map(|(name, value)| (name, value)))
            .args(["--target-dir", "target"])
            .env("CARGO_HOME", home);
        if let Some(rustc) = &self.rustc {
            command.env("RUSTC", rustc);
        }
    }
}

/// the Cargo and rustc a Cargo build beside a Shikumi build runs: the ones the toolchain directory
/// Shikumi builds with links, so both sides build with one release, never what the bench's own
/// environment finds. a comparison toolchain's rustc is the bench's timer, so its Cargo builds
/// are timed as its Shikumi builds are.
#[derive(Debug, Clone)]
pub struct CargoTools {
    pub cargo: PathBuf,
    pub rustc: PathBuf,
}

impl CargoTools {
    pub fn of(toolchain: &Path) -> Result<Self, String> {
        let dir = shikumi_derivation::StoreDir::default();
        let linked = shikumi_rust::Toolchain::from_links(toolchain, &dir)
            .map_err(|e| format!("reading the toolchain {}: {e}", toolchain.display()))?;
        Ok(Self {
            rustc: PathBuf::from(linked.rustc_program(&dir)),
            cargo: linked.cargo,
        })
    }
}

/// refuses a Cargo config in `dir` or any directory above it that sets what the baseline can't
/// override. Cargo looks for its configs from its working directory up, by the path the kernel
/// gives for it, so the walk follows that path however `dir` was given.
fn refuse_configs(dir: &Path) -> Result<(), BaselineError> {
    resolved(dir)
        .map_err(io_error(format!("resolving {}", dir.display())))?
        .ancestors()
        .try_for_each(|ancestor| refuse_config_in(&ancestor.join(".cargo")))
}

/// the nearest directory at or above `dir` that exists, from the root and through no link. a bar
/// is refused before it makes its work directory, and what doesn't exist yet holds no config.
fn resolved(dir: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(dir)?;
    for ancestor in absolute.ancestors() {
        match ancestor.canonicalize() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            found => return found,
        }
    }
    Ok(absolute)
}

/// refuses a Cargo config directly in `dir`, as Cargo reads one from `.cargo` or a home.
fn refuse_config_in(dir: &Path) -> Result<(), BaselineError> {
    for name in ["config", "config.toml"] {
        let config = dir.join(name);
        let text = match std::fs::read_to_string(&config) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io_error(format!("reading {}", config.display()))(e)),
        };
        if let Some(key) = configures_build(&text) {
            return Err(BaselineError::Refused { config, key });
        }
    }
    Ok(())
}

/// the first setting in a Cargo config that changes how rustc builds and that the baseline can't
/// override from its environment. that's a profile or env table, rustflags under `build` or a
/// `target` table, or a `build` key for the compiler, its wrappers, target or parallelism. the
/// target directory and incremental are overridden instead. the config is read line by line
/// rather than as TOML, since a dotted key or a table header names the setting either way.
fn configures_build(text: &str) -> Option<String> {
    const BUILD: &[&str] = &[
        "rustc",
        "rustc-wrapper",
        "rustc-workspace-wrapper",
        "target",
        "jobs",
        "pipelining",
    ];
    let mut table = String::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let key = if let Some(header) = line.strip_prefix('[') {
            table = header
                .trim_matches(|c| c == '[' || c == ']')
                .trim()
                .to_owned();
            table.clone()
        } else {
            let key = line
                .split('=')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"');
            if table.is_empty() {
                key.to_owned()
            } else {
                format!("{table}.{key}")
            }
        };
        let flags = key.trim_matches('"').ends_with("rustflags");
        let mut parts = key.split('.');
        let refused = match parts.next() {
            Some("profile" | "env") => true,
            Some("target") => flags,
            Some("build") => flags || parts.next().is_some_and(|k| BUILD.contains(&k)),
            _ => false,
        };
        if refused {
            return Some(key);
        }
    }
    None
}

/// after a cold build, the incremental directory exists exactly when incremental is on: a bar
/// row named incremental that left none wasn't.
pub(crate) fn check_incremental(dir: &Path, incremental: bool) -> Result<(), BaselineError> {
    let sessions = dir.join("target/debug/incremental");
    let present = std::fs::read_dir(&sessions).is_ok_and(|mut entries| entries.next().is_some());
    if present == incremental {
        Ok(())
    } else {
        Err(BaselineError::Unexpected {
            scenario: Scenario::Cold,
            detail: format!(
                "incremental was {}, but {} {}",
                if incremental { "on" } else { "off" },
                sessions.display(),
                if present {
                    "holds sessions"
                } else {
                    "is empty or missing"
                }
            ),
        })
    }
}

/// the scenarios in the only order that makes them meaningful: each one builds on the state the
/// previous one left, and the edits stack.
pub const SEQUENCE: [Scenario; 6] = [
    Scenario::Cold,
    Scenario::NoOp,
    Scenario::OneFunctionEdit,
    Scenario::PublicSignatureEdit,
    Scenario::PublicItemEdit,
    Scenario::IdenticalOutputEdit,
];

/// what the bar times after [`SEQUENCE`], each an edit the sequence made, built straight after a
/// build without it.
pub const BACK_TO_BACK: [Scenario; 2] = [Scenario::BackToBackLeafEdit, Scenario::BackToBackHubEdit];

/// runs every scenario and hands each record to `sink` as soon as it's measured, so an interrupted
/// run keeps what it finished. each iteration and incremental setting builds a freshly generated
/// workspace in place, with its own target directory, through [`SEQUENCE`]. each build reuses the
/// session the previous one left.
pub fn run(
    config: &BaselineConfig,
    sink: &mut dyn FnMut(&Record) -> io::Result<()>,
) -> Result<(), BaselineError> {
    let candidate = Candidate::cargo(cargo_version(&config.cargo)?);
    let isolation = Isolation::new(&config.work_dir, None, std::env::vars_os())?;
    let workspace = &config.workspace;
    let base = workspace.render();
    let fixture = Fixture::RustWorkspace {
        seed: workspace.seed(),
        parameters: workspace.params().clone(),
        digest: base.digest(),
    };
    let model = fixture.model().map_err(|e| BaselineError::Record {
        scenario: Scenario::Cold,
        detail: e.to_string(),
    })?;

    for iteration in 0..config.iterations {
        for incremental in [false, true] {
            let dir = config.work_dir.join(format!(
                "run-{iteration}-incremental-{}",
                if incremental { "on" } else { "off" }
            ));
            base.write_new(&dir).map_err(io_error(format!(
                "writing the fixture to {}",
                dir.display()
            )))?;

            let mut applied = Edits::default();
            for scenario in SEQUENCE {
                if let Some(edit) = scenario.edit() {
                    // the edit is the developer's, not the build's, so it's written before the
                    // timer starts.
                    let patch = workspace.patch(edit, applied);
                    std::fs::write(dir.join(&patch.path), patch.contents)
                        .map_err(io_error(format!("applying the {scenario:?} edit")))?;
                    applied = applied.with(edit);
                }
                let expected = scenario
                    .expected_built(&model, crate::record::Mechanism::Cargo)
                    .expect("every scenario in the sequence is a build");
                let (measurement, compiled, _, _) = build(
                    &config.cargo,
                    &dir,
                    config.selection,
                    incremental,
                    scenario,
                    &isolation,
                    false,
                )?;
                check_compiled(scenario, compiled, expected)?;
                if scenario == Scenario::Cold {
                    check_incremental(&dir, incremental)?;
                }
                let measured = Measured {
                    scenario,
                    incremental,
                    iteration,
                    measurement,
                    compiled,
                    expected,
                };
                let record = measured.record(
                    &config.machine,
                    &config.run,
                    config.selection,
                    &candidate,
                    &fixture,
                    model.graph.units,
                )?;
                sink(&record).map_err(io_error("writing a record"))?;
            }
            shikumi_tree::remove_tree(&dir)
                .map_err(io_error(format!("removing {}", dir.display())))?;
        }
    }
    Ok(())
}

/// one Cargo build as it was measured and checked.
pub(crate) struct Measured {
    pub(crate) scenario: Scenario,
    pub(crate) incremental: bool,
    pub(crate) iteration: u32,
    pub(crate) measurement: Measurement,
    pub(crate) compiled: u32,
    pub(crate) expected: u32,
}

impl Measured {
    /// the build's record. the whole Cargo process is its one step, compiling, and the record's
    /// own rules check the count Cargo reported against the model once more.
    pub(crate) fn record(
        self,
        machine: &Machine,
        run: &RunIdentity,
        selection: Selection,
        candidate: &Candidate,
        fixture: &Fixture,
        units: u32,
    ) -> Result<Record, BaselineError> {
        let Self {
            scenario,
            incremental,
            iteration,
            measurement,
            compiled,
            expected,
        } = self;
        let Measurement {
            started_at_unix_ms,
            start_ns,
            wall_time_ns,
            process_tree,
            job,
            machine: machine_cpu,
            peak_memory_bytes,
            conditions,
        } = measurement;
        let trace = Trace::starting_at(start_ns);
        trace.record(
            Step::Compile,
            None,
            &[shikumi_trace::Release::Start],
            start_ns,
            start_ns + wall_time_ns,
        );
        let invalid = |detail: String| BaselineError::Record { scenario, detail };
        let steps = steps::of(trace).map_err(|e| invalid(e.to_string()))?;
        Record::new(RecordParts {
            started_at_unix_ms,
            machine: machine.clone(),
            nix: None,
            candidate: candidate.clone(),
            run: run.clone(),
            transport: None,
            fixture: fixture.clone(),
            scenario,
            selection: Some(selection),
            incremental: Some(incremental),
            iteration,
            slots: None,
            wall_time_ns,
            cpu: Cpu::ProcessTree {
                process_tree,
                job,
                machine: machine_cpu,
            },
            buckets: steps.buckets,
            covered_ns: steps.covered_ns,
            outcome: Outcome::Build {
                built: compiled,
                skipped: units.saturating_sub(compiled),
                expected_built: expected,
                source_bytes_sent: 0,
                output_bytes_sent: 0,
                identity: Identity::Unreferenced,
                warm: None,
                late: None,
                held: None,
                critical_path: None,
                owner_wait_ns: None,
                trace_version: None,
            },
            store_valid_paths: None,
            peak_memory_bytes,
            conditions,
            short_memory: None,
            beside_owner: None,
            load: None,
            in_process: None,
        })
        .map_err(|e| invalid(e.to_string()))
    }
}

/// the Cargo command [`build`] runs.
fn command(
    cargo: &Path,
    dir: &Path,
    selection: Selection,
    incremental: bool,
    isolation: &Isolation,
) -> Command {
    let mut command = Command::new(cargo);
    command
        .args(selection.cargo())
        .args(["--offline", "--workspace"])
        .current_dir(dir);
    isolation.apply(&mut command, dir);
    command
        .env("CARGO_INCREMENTAL", if incremental { "1" } else { "0" })
        .env("CARGO_TERM_COLOR", "never")
        .env("CARGO_TERM_QUIET", "false")
        .env("CARGO_TERM_VERBOSE", "false");
    command
}

/// one incremental Cargo build of `dir`, untimed, following each process `follow` picks.
pub(crate) fn traced(
    cargo: &Path,
    dir: &Path,
    selection: Selection,
    isolation: &Isolation,
    scenario: Scenario,
    follow: impl Fn(&[String]) -> bool + Send,
) -> Result<Vec<shikumi_sandbox::count::Followed>, BaselineError> {
    let mut command = command(cargo, dir, selection, true, isolation);
    let (output, _, followed) = shikumi_sandbox::count::trace(|| command.output(), follow)
        .map_err(io_error("running cargo"))?;
    let output = output.map_err(io_error("running cargo"))?;
    if !output.status.success() {
        return Err(BaselineError::Build {
            scenario,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(followed)
}

/// builds and returns the measurement with the number of crates Cargo reported compiling.
pub(crate) fn build(
    cargo: &Path,
    dir: &Path,
    selection: Selection,
    incremental: bool,
    scenario: Scenario,
    isolation: &Isolation,
    counted: bool,
) -> Result<(Measurement, u32, Option<Counts>, String), BaselineError> {
    let mut command = command(cargo, dir, selection, incremental, isolation);
    let (measurement, output, counts) =
        run_measured(&mut command, counted).map_err(io_error("running cargo"))?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        return Err(BaselineError::Build { scenario, stderr });
    }
    let compiled = stderr
        .lines()
        .filter(|line| line.trim_start().starts_with("Compiling "))
        .count();
    Ok((
        measurement,
        u32::try_from(compiled).unwrap_or(u32::MAX),
        counts,
        stderr,
    ))
}

/// one untimed incremental Cargo build of `dir`, as [`build`] runs one but with `--timings`, which
/// samples the machine through the build and renders a report at its end: its wall time, and the
/// report Cargo wrote.
pub(crate) fn timings(
    cargo: &Path,
    dir: &Path,
    selection: Selection,
    scenario: Scenario,
    isolation: &Isolation,
) -> Result<(u64, String), BaselineError> {
    let mut command = command(cargo, dir, selection, true, isolation);
    command.arg("--timings");
    let started = std::time::Instant::now();
    let output = command
        .output()
        .map_err(io_error("running cargo with --timings"))?;
    let wall_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    if !output.status.success() {
        return Err(BaselineError::Build {
            scenario,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    let report = dir.join("target/cargo-timings/cargo-timing.html");
    let html = std::fs::read_to_string(&report)
        .map_err(io_error(format!("reading {}", report.display())))?;
    Ok((wall_ns, html))
}

/// a scenario that compiled other than the fixture's dependency model predicts measured
/// something other than its name: a no-op that rebuilt, an edit Cargo never saw, or an edit that
/// landed in the wrong crate.
pub(crate) fn check_compiled(
    scenario: Scenario,
    compiled: u32,
    expected: u32,
) -> Result<(), BaselineError> {
    if compiled == expected {
        Ok(())
    } else {
        Err(BaselineError::Unexpected {
            scenario,
            detail: format!(
                "cargo compiled {compiled} crates where the fixture predicts {expected}"
            ),
        })
    }
}

pub(crate) fn cargo_version(cargo: &Path) -> Result<Text, BaselineError> {
    let output = Command::new(cargo)
        .arg("--version")
        .output()
        .map_err(io_error(format!("running {} --version", cargo.display())))?;
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Text::new(version).map_err(|e| BaselineError::Io {
        context: format!("{} --version", cargo.display()),
        source: io::Error::new(io::ErrorKind::InvalidData, e.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measure::machine;
    use shikumi_fixtures::rust_workspace::{LargeCrateParams, Percent, RustWorkspaceParams};
    use std::num::NonZeroU32;

    // a Cargo row runs under a stated environment: a variable of the session that started the
    // bench never reaches it, where it would show in the per-unit comparison as a difference
    // between the tools. the row still finds its programs and gets the home it's given.
    #[test]
    fn a_cargo_row_takes_only_the_stated_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = std::env::var_os("PATH").unwrap();
        let launching = [
            ("PATH".into(), path.clone()),
            ("SHIKUMI_PLANTED_SESSION".into(), "launcher".into()),
            ("CARGO_PROFILE_DEV_OPT_LEVEL".into(), "3".into()),
        ];
        let isolation = Isolation::new(dir.path(), None, launching).unwrap();
        // `sh -c env` takes the arguments the row adds after it as its own `$0` and `$1`.
        let mut command = Command::new("sh");
        command.args(["-c", "env"]);
        isolation.apply(&mut command, dir.path());
        let output = command.output().unwrap();
        assert!(output.status.success());
        let seen = String::from_utf8_lossy(&output.stdout);
        let names: Vec<&str> = seen
            .lines()
            .filter_map(|line| line.split('=').next())
            .collect();
        assert!(
            !names.contains(&"SHIKUMI_PLANTED_SESSION")
                && !names.contains(&"CARGO_PROFILE_DEV_OPT_LEVEL"),
            "the launching environment reached the row: {names:?}"
        );
        assert!(
            seen.lines()
                .any(|line| line == format!("PATH={}", path.to_string_lossy()))
                && names.contains(&"CARGO_HOME"),
            "{seen}"
        );
    }

    // runs real Cargo builds of a tiny workspace, so it proves the scenario order, the edit
    // detection and the records end to end rather than any one piece, for the default selection
    // and the one that adds test harnesses, which Cargo still reports a package at a time.
    #[test]
    fn runs_every_scenario_both_ways_and_writes_valid_records() {
        let nz = |n| NonZeroU32::new(n).unwrap();
        let params = RustWorkspaceParams {
            crates: nz(3),
            depth: nz(2),
            dependencies_per_crate: nz(2),
            modules_per_crate: nz(2),
            functions_per_module: nz(3),
            generic_percent: Percent::new(50).unwrap(),
            large_crate: Some(LargeCrateParams {
                modules: nz(3),
                functions_per_module: nz(4),
                dependencies: nz(2),
            }),
        };
        for selection in [Selection::Default, Selection::Tests] {
            let work = tempfile::tempdir().unwrap();
            let config = BaselineConfig {
                workspace: RustWorkspace::generate(11, params.clone()).unwrap(),
                iterations: 1,
                work_dir: work.path().to_owned(),
                cargo: PathBuf::from(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())),
                selection,
                machine: machine(Some(Text::new("test-machine").unwrap())).unwrap(),
                run: crate::record::RunIdentity {
                    commit: crate::record::Commit::new("3a0bd5a0b432f2d07237e04e4c460cdd7939ce6d")
                        .unwrap(),
                    repetition: 2,
                    built: None,
                    placement: None,
                },
            };
            let mut lines = Vec::new();
            run(&config, &mut |record| {
                lines.push(record.to_json_line());
                Ok(())
            })
            .unwrap();

            let records: Vec<Record> = lines
                .iter()
                .map(|line| Record::from_json_line(line).unwrap())
                .collect();
            let seen: Vec<(Scenario, Option<bool>)> = records
                .iter()
                .map(|r| (r.scenario(), r.incremental()))
                .collect();
            let mut expected = Vec::new();
            for incremental in [false, true] {
                for scenario in SEQUENCE {
                    expected.push((scenario, Some(incremental)));
                }
            }
            assert_eq!(seen, expected);
            assert!(records.iter().all(|r| r.graph().units == 4
                && r.nix().is_none()
                && r.selection() == Some(selection)));
            // Cargo never reads the notes file, so the identical-output edit compiles nothing.
            assert!(records.iter().all(|r| {
                r.scenario() != Scenario::IdenticalOutputEdit
                    || matches!(r.outcome(), Outcome::Build { built: 0, .. })
            }));
            assert!(
                std::fs::read_dir(work.path()).unwrap().next().is_none(),
                "run directories were left behind"
            );
        }
    }

    #[test]
    fn a_workspace_under_a_cargo_config_is_refused() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".cargo")).unwrap();
        std::fs::write(
            root.path().join(".cargo/config.toml"),
            "[build]\nrustc-wrapper = \"sccache\"\n",
        )
        .unwrap();
        let workspace = root.path().join("deep/ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let error = refuse_configs(&workspace).unwrap_err();
        assert!(error.to_string().contains("build.rustc-wrapper"), "{error}");
        for refused in [
            "[build]\nrustc = \"/opt/rustc\"",
            "[profile.dev]\nincremental = false",
            "build.jobs = 1",
            "[env]\nRUSTFLAGS = \"-g\"",
            "[build]\nrustflags = [\"-g\"]",
            "[target.'cfg(all())']\nrustflags = [\"--cfg\", \"x\"]",
            "[target.\"x86_64-unknown-linux-gnu\"]\n\"rustflags\" = [ \"-Cforce-frame-pointers=yes\" ]",
        ] {
            assert!(configures_build(refused).is_some(), "{refused}");
        }
        let clean = tempfile::tempdir().unwrap();
        assert!(refuse_configs(clean.path()).is_ok());
    }

    // the bar checks its work directory before making it, and Cargo reads the configs above where
    // a link leads, so both are held to what's above the real directory.
    #[cfg(unix)]
    #[test]
    fn a_work_directory_not_made_yet_or_behind_a_link_is_held_to_the_configs_above_it() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".cargo")).unwrap();
        std::fs::write(
            root.path().join(".cargo/config.toml"),
            "[build]\nrustflags = [\"-g\"]\n",
        )
        .unwrap();
        assert!(refuse_configs(&root.path().join("not/made/yet")).is_err());
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let link = elsewhere.path().join("work");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(refuse_configs(&link).is_err());
    }

    // the Nix build sandbox vendors crates through a Cargo config in `/build/.cargo`, above every
    // temporary directory there, which also names the target's linker (nixpkgs f9a75f41,
    // pkgs/build-support/rust/hooks/cargo-setup-hook.sh, with its flags taken out by the checks).
    // that changes nothing the baseline measures.
    #[test]
    fn a_vendoring_config_above_the_workspace_is_allowed() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".cargo")).unwrap();
        std::fs::write(
            root.path().join(".cargo/config.toml"),
            "[target.\"x86_64-unknown-linux-gnu\"]\n\"linker\" = \"cc\"\n\n[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n[source.vendored-sources]\ndirectory = \"/build/cargo-vendor-dir\"\n",
        )
        .unwrap();
        let workspace = root.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        assert!(refuse_configs(&workspace).is_ok());
    }

    // Cargo beside a Shikumi build runs the cargo and rustc its toolchain links, whatever the
    // bench's own PATH finds, so a run measuring another release builds both sides with it.
    #[test]
    fn cargo_beside_shikumi_runs_its_toolchain_s_cargo_and_rustc() {
        let toolchain = std::env::var_os(shikumi_rust::TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let tools = CargoTools::of(Path::new(&toolchain)).unwrap();
        let dir = shikumi_derivation::StoreDir::default();
        let linked = shikumi_rust::Toolchain::from_links(Path::new(&toolchain), &dir).unwrap();
        assert_eq!(tools.cargo, linked.cargo);
        let work = tempfile::tempdir().unwrap();
        let isolation = Isolation::new(work.path(), None, std::env::vars_os())
            .unwrap()
            .with_tools(&tools);
        let mut command = Command::new(&tools.cargo);
        isolation.apply(&mut command, work.path());
        let rustc = command
            .get_envs()
            .find(|(name, _)| *name == "RUSTC")
            .and_then(|(_, value)| value);
        assert_eq!(
            rustc,
            Some(std::ffi::OsStr::new(&linked.rustc_program(&dir)))
        );
    }

    // a workspace's own config rustflags reach Cargo's rustc, as they reach Shikumi's, so a
    // workspace whose source needs a `--cfg` its config sets builds on Cargo's side.
    #[test]
    fn cargo_takes_the_workspace_s_own_config_rustflags() {
        let work = tempfile::tempdir().unwrap();
        let ws = work.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join(".cargo")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"planted\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("src/lib.rs"),
            "#[cfg(not(planted))]\ncompile_error!(\"the workspace's --cfg planted didn't arrive\");\n",
        )
        .unwrap();
        std::fs::write(
            ws.join(".cargo/config.toml"),
            "[target.'cfg(all())']\nrustflags = [\"--cfg\", \"planted\"]\n",
        )
        .unwrap();
        let isolation = Isolation::new(work.path(), None, std::env::vars_os()).unwrap();
        let mut command = Command::new("cargo");
        command.args(["build", "--offline", "-q"]).current_dir(&ws);
        isolation.apply(&mut command, &ws);
        let built = command.output().unwrap();
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
    }

    // the row named incremental has to have left incremental sessions, and the row named off
    // none, or the bar was measured against something else.
    #[test]
    fn an_incremental_directory_that_contradicts_the_row_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check_incremental(dir.path(), false).is_ok());
        assert!(check_incremental(dir.path(), true).is_err());
        let sessions = dir.path().join("target/debug/incremental/c0000-x");
        std::fs::create_dir_all(sessions).unwrap();
        assert!(check_incremental(dir.path(), true).is_ok());
        assert!(check_incremental(dir.path(), false).is_err());
    }

    #[test]
    fn a_count_other_than_the_model_predicts_is_rejected() {
        // an edit that landed in the hub instead of a leaf rebuilds everything. only the exact
        // count tells that apart from a one-function edit.
        assert!(check_compiled(Scenario::OneFunctionEdit, 4, 1).is_err());
        assert!(check_compiled(Scenario::PublicSignatureEdit, 1, 4).is_err());
        assert!(check_compiled(Scenario::NoOp, 1, 0).is_err());
        assert!(check_compiled(Scenario::Cold, 3, 4).is_err());
        assert!(check_compiled(Scenario::OneFunctionEdit, 1, 1).is_ok());
    }
}
