//! `shikumi-platform guest`: a machine's run of its checks, as root in the guest. each check runs
//! as the user the daemon doesn't trust, and is judged here. [the platform
//! matrix](../../../docs/architecture/harnesses.md#the-platform-matrix) says where it runs.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use shikumi_conformance::report::{Document, Verdict};

use crate::process::{self, Busy};
use crate::report::{Check, Cost, Facts, GuestReport, Kind, Outcome, Planted, Step};

/// where a step ends at the latest: past it, the step fails naming the deadline. the conformance
/// harness fails an operation that waits ten minutes itself, so this only catches a hang outside
/// one.
const DEADLINE: Duration = Duration::from_secs(3 * 3600);

/// the conformance case `--perturb` alters in a fault run (crates/conformance/src/cases.rs).
pub(crate) const PERTURBED: &str = "no-inputs";

/// what the guest prints on the console as each check starts, before the check's name. the host
/// reads it to name the check a boot stopped in.
pub(crate) const STARTING: &str = "shikumi-platform: running ";

#[derive(Debug, clap::Args)]
pub(crate) struct GuestArgs {
    /// where the report and every step's output go.
    #[arg(long)]
    pub(crate) out: PathBuf,
    /// the user every check runs as.
    #[arg(long, default_value = "alice")]
    pub(crate) user: String,
    /// a directory of the payload's tools, put on PATH after what the route's login gives.
    #[arg(long)]
    pub(crate) tools: PathBuf,
    /// the conformance harness's run, given a transport and any further arguments, which prints
    /// the harness's report on stdout.
    #[arg(long)]
    pub(crate) conformance: PathBuf,
    /// the registry checks' run, given an output directory and optionally a references
    /// directory in place of the tracked one.
    #[arg(long)]
    pub(crate) registry: PathBuf,
    /// the tracked references the registry checks hold declarations to.
    #[arg(long)]
    pub(crate) references: PathBuf,
    /// an escape test binary and the filter it runs, as `<path>=<filter>`, again for more.
    #[arg(long = "sandbox-test")]
    pub(crate) sandbox_tests: Vec<String>,
    /// the test binary and filter the escape check's planted fault runs, as `<path>=<filter>`: one
    /// whose every test fails at once without busybox.
    #[arg(long = "sandbox-fault-test")]
    pub(crate) sandbox_fault_test: Vec<String>,
    /// the busybox the sandbox's tests run.
    #[arg(long)]
    pub(crate) busybox: PathBuf,
    /// the packaged `shikumi` and `shikumi-bench`, for the no-op build.
    #[arg(long)]
    pub(crate) shikumi: PathBuf,
    #[arg(long)]
    pub(crate) bench: PathBuf,
    /// the toolchain's cargo, which writes the no-op fixture's lock.
    #[arg(long)]
    pub(crate) cargo: PathBuf,
    /// this binary, as the user runs it.
    #[arg(long)]
    pub(crate) tool: PathBuf,
    /// the root the machine's files are read under, which the daemon's mode and the security
    /// modules are read again from as root.
    #[arg(long, default_value = "/")]
    pub(crate) root: PathBuf,
    /// the kernel's CPU counters, which every step's CPU is read from.
    #[arg(long, default_value = "/proc/stat")]
    pub(crate) proc_stat: PathBuf,
    /// a check to run, again for more. a run with none reads the facts alone.
    #[arg(long = "only", value_parser = shikumi_closed::named::<Check>)]
    pub(crate) only: Vec<Check>,
    /// the one check whose fault this run plants, which then runs alone.
    #[arg(long, value_parser = shikumi_closed::named::<Check>)]
    pub(crate) fault: Option<Check>,
}

/// what a step's commands gave: their exit, their output files and their cost.
struct Commands {
    success: bool,
    detail: String,
    cost: Cost,
    output: Vec<String>,
}

pub(crate) fn run(args: &GuestArgs) -> Result<GuestReport, String> {
    std::fs::create_dir_all(&args.out)
        .map_err(|error| format!("{}: {error}", args.out.display()))?;
    let home = PathBuf::from(format!("/home/{}", args.user));
    let busy = Busy::new(args.proc_stat.clone());
    if args.fault == Some(Check::SandboxFallback) {
        // the planted fault: no user namespace can be made, so the sandbox can't start.
        std::fs::write("/proc/sys/user/max_user_namespaces", "0")
            .map_err(|error| format!("turning user namespaces off: {error}"))?;
    }
    let mut facts = facts(args, &busy, &home)?;
    let root = crate::facts::Root::new(args.root.clone());
    facts.daemon = crate::facts::daemon(&root, Path::new(shikumi_transport::LOCAL_SOCKET));
    facts.security = crate::facts::security(&root);
    let runs = |check: Check| match args.fault {
        Some(fault) => fault == check,
        None => args.only.contains(&check),
    };
    // the fallback is judged from the no-op's first build, so whichever of the two runs first
    // runs the no-op, and the no-op's step waits here for its own turn.
    let mut noop_step = None;
    let mut steps = Vec::new();
    for &check in Check::ALL {
        if !runs(check) {
            continue;
        }
        println!("{STARTING}{}", check.as_str());
        let step = match check.kind() {
            Kind::Conformance(transport) => conformance(args, &busy, &facts, check, transport),
            Kind::Escape => escape(args, &busy, &facts),
            Kind::Registry => registry(args, &busy, &home),
            Kind::Fallback => {
                noop_step.get_or_insert_with(|| noop(args, &busy));
                fallback(args, &facts)
            }
            Kind::NoOp => noop_step.take().unwrap_or_else(|| noop(args, &busy)),
        };
        steps.push(step);
    }
    let report = GuestReport { facts, steps };
    let path = args.out.join("report.json");
    std::fs::write(&path, shikumi_contract::render_json(&report))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(report)
}

fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// runs `words` as the user, through a login shell, so it has the PATH the route gave that user,
/// with stdout and stderr to `<name>.stdout` and `<name>.stderr` in the output directory.
fn as_user(
    args: &GuestArgs,
    busy: &Busy,
    name: &str,
    words: &[String],
    env: &[(&str, String)],
) -> Commands {
    let mut line = format!(
        "export PATH=\"$PATH:{}\"; ",
        args.tools.join("bin").display()
    );
    for (key, value) in env {
        let _ = write!(line, "export {key}={}; ", quoted(value));
    }
    line.push_str("exec");
    for word in words {
        line.push(' ');
        line.push_str(&quoted(word));
    }
    let (stdout, stderr) = (format!("{name}.stdout"), format!("{name}.stderr"));
    let files = (|| {
        Ok::<_, std::io::Error>((
            std::fs::File::create(args.out.join(&stdout))?,
            std::fs::File::create(args.out.join(&stderr))?,
        ))
    })();
    let (out, err) = match files {
        Ok(files) => files,
        Err(error) => {
            return Commands {
                success: false,
                detail: format!("opening {name}'s output: {error}"),
                cost: Cost::default(),
                output: Vec::new(),
            };
        }
    };
    let before = busy.ms();
    let mut command = shikumi_descriptors::command("runuser");
    command
        .args(["--login", &args.user, "--command", &line])
        .stdout(out)
        .stderr(err);
    let ran = process::run(&mut command, Some(DEADLINE));
    let output = vec![stdout, stderr.clone()];
    match ran {
        Ok(ran) => Commands {
            success: ran.status.success() && !ran.timed_out,
            detail: if ran.timed_out {
                format!("ran past its deadline of {} s", DEADLINE.as_secs())
            } else {
                format!("{}; {}", ran.status, last_line(&args.out.join(&stderr)))
            },
            cost: Cost {
                wall_ms: ran.cost.wall_ms,
                cpu_ms: busy.ms().saturating_sub(before),
            },
            output,
        },
        Err(error) => Commands {
            success: false,
            detail: format!("starting runuser: {error}"),
            cost: Cost::default(),
            output,
        },
    }
}

fn last_line(path: &Path) -> String {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| {
            text.lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// the step `ran` makes of `check`: passed with `passed`, or failed with what it said.
fn step(check: Check, ran: Commands, passed: &str) -> Step {
    if ran.success {
        Step::pass(check, passed.to_owned(), ran.cost, ran.output)
    } else {
        Step::fail(check, &ran.detail, ran.cost, ran.output)
    }
}

fn facts(args: &GuestArgs, busy: &Busy, home: &Path) -> Result<Facts, String> {
    let words = [
        args.tool.display().to_string(),
        "facts".to_owned(),
        "--work".to_owned(),
        home.join("facts").display().to_string(),
    ];
    let ran = as_user(args, busy, "facts", &words, &[]);
    if !ran.success {
        return Err(format!("reading the machine's facts: {}", ran.detail));
    }
    let path = args.out.join("facts.stdout");
    let text =
        std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))
}

fn conformance(
    args: &GuestArgs,
    busy: &Busy,
    facts: &Facts,
    check: Check,
    transport: &str,
) -> Step {
    if transport == "socket" && facts.daemon.mode == crate::report::DaemonMode::None {
        return Step::skipped(check, "there's no daemon socket".to_owned());
    }
    let mut words = vec![args.conformance.display().to_string(), transport.to_owned()];
    if args.fault == Some(check) {
        // the case is among the derivation cases, which the harness stops after, so the fault
        // costs those cases and not the transport's whole run.
        words.extend([
            "--perturb".to_owned(),
            PERTURBED.to_owned(),
            "--cases-only".to_owned(),
        ]);
    }
    let ran = as_user(args, busy, check.as_str(), &words, &[]);
    // the harness's report is the run's stdout.
    let report = std::fs::read_to_string(args.out.join(&ran.output[0]))
        .ok()
        .and_then(|text| serde_json::from_str::<Document>(&text).ok());
    let counts = report.as_ref().map_or_else(
        || "it wrote no report".to_owned(),
        |report| {
            format!(
                "{} checks, {} failed, {} notes",
                report.counts.compared, report.counts.failed, report.counts.notes
            )
        },
    );
    // a run that passed with no report to read is a harness that didn't say what it checked.
    let mut step = if ran.success && report.is_some() {
        Step::pass(
            check,
            format!("every check held: {counts}"),
            ran.cost,
            ran.output,
        )
    } else if ran.success {
        Step::fail(
            check,
            &format!("it passed, but {counts}"),
            ran.cost,
            ran.output,
        )
    } else {
        let detail = format!("{}; {counts}", ran.detail);
        Step::fail(check, &detail, ran.cost, ran.output)
    };
    step.planted = report.and_then(|report| {
        report.case(PERTURBED).map(|verdict| Planted {
            case: PERTURBED.to_owned(),
            outcome: if verdict == Verdict::Fail {
                Outcome::Fail
            } else {
                Outcome::Pass
            },
        })
    });
    step
}

fn escape(args: &GuestArgs, busy: &Busy, facts: &Facts) -> Step {
    let check = Check::SandboxEscape;
    if !facts.sandbox.works {
        return Step::skipped(
            check,
            format!(
                "the owned sandbox can't start here: {}",
                facts.sandbox.detail
            ),
        );
    }
    if args.sandbox_tests.is_empty() {
        return Step::fail(
            check,
            "the payload has no escape test binaries",
            Cost::default(),
            Vec::new(),
        );
    }
    // the planted fault: the attacks can't find the busybox every one runs, which fails each at
    // once. the slot's own tests aren't run with it: without busybox,
    // `a_slot_dropped_as_its_runtime_shuts_down_still_waits_for_its_processes` makes no progress.
    let (busybox, tests) = if args.fault == Some(check) {
        (
            "/nonexistent/busybox".to_owned(),
            args.sandbox_fault_test.as_slice(),
        )
    } else {
        (
            args.busybox.display().to_string(),
            args.sandbox_tests.as_slice(),
        )
    };
    let mut cost = Cost::default();
    let mut output = Vec::new();
    let mut passed = 0u64;
    for (index, given) in tests.iter().enumerate() {
        let Some((binary, filter)) = given.split_once('=') else {
            return Step::fail(
                check,
                &format!("{given:?} isn't <path>=<filter>"),
                cost,
                output,
            );
        };
        let words = [
            binary.to_owned(),
            filter.to_owned(),
            "--test-threads=1".to_owned(),
        ];
        let env = [("SHIKUMI_TEST_BUSYBOX", busybox.clone())];
        let ran = as_user(
            args,
            busy,
            &format!("{}-{index}", check.as_str()),
            &words,
            &env,
        );
        cost = cost.add(ran.cost);
        output.extend(ran.output.iter().cloned());
        let count = passed_count(&args.out.join(&ran.output[0]));
        if !ran.success || count == 0 {
            let detail = if ran.success {
                format!("{binary} ran no test matching {filter:?}")
            } else {
                ran.detail
            };
            return Step::fail(check, &detail, cost, output);
        }
        passed += count;
    }
    Step::pass(check, format!("{passed} tests passed"), cost, output)
}

/// the tests libtest's summary says passed, `test result: ok. N passed; ...`.
fn passed_count(stdout: &Path) -> u64 {
    std::fs::read_to_string(stdout)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.strip_prefix("test result: ok. "))
        .filter_map(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .sum()
}

fn registry(args: &GuestArgs, busy: &Busy, home: &Path) -> Step {
    let check = Check::Registry;
    let out = home.join("registry");
    let mut words = vec![
        args.registry.display().to_string(),
        out.display().to_string(),
    ];
    if args.fault == Some(check) {
        match planted_references(&args.references, &home.join("planted-references")) {
            Ok(planted) => words.push(planted.display().to_string()),
            Err(error) => {
                return Step::fail(
                    check,
                    &format!("planting the fault: {error}"),
                    Cost::default(),
                    Vec::new(),
                );
            }
        }
    }
    step(
        check,
        as_user(args, busy, check.as_str(), &words, &[]),
        "every fixture serialized as tracked, and every planted build was refused",
    )
}

/// a copy of `references`, owned by nobody but readable by all, whose first reference by name
/// has a line added, so a run held to it has to fail.
fn planted_references(references: &Path, into: &Path) -> Result<PathBuf, String> {
    process::copy_tree(references, into)?;
    let io = |error: std::io::Error| format!("{}: {error}", into.display());
    let mut files = Vec::new();
    let mut pending = vec![into.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).map_err(io)? {
            let path = entry.map_err(io)?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                files.push(path);
            }
        }
    }
    files.sort();
    let first = files
        .first()
        .ok_or_else(|| "the references hold no JSON file".to_owned())?;
    let mut text = std::fs::read_to_string(first).map_err(io)?;
    text.push('\n');
    std::fs::write(first, text).map_err(io)?;
    process::output(
        shikumi_descriptors::command("chmod")
            .args(["-R", "a+rX"])
            .arg(into),
        "opening the planted references to everyone",
    )?;
    Ok(into.to_owned())
}

fn noop(args: &GuestArgs, busy: &Busy) -> Step {
    let check = Check::NoOp;
    let out = args.out.join("no-op");
    if let Err(error) = std::fs::create_dir_all(&out) {
        let detail = format!("{}: {error}", out.display());
        return Step::fail(check, &detail, Cost::default(), Vec::new());
    }
    if let Err(error) = process::output(
        shikumi_descriptors::command("chown")
            .arg(&args.user)
            .arg(&out),
        "giving the no-op's output directory to its user",
    ) {
        return Step::fail(check, &error, Cost::default(), Vec::new());
    }
    let mut words = vec![
        args.tool.display().to_string(),
        "noop".to_owned(),
        "--shikumi".to_owned(),
        args.shikumi.display().to_string(),
        "--bench".to_owned(),
        args.bench.display().to_string(),
        "--cargo".to_owned(),
        args.cargo.display().to_string(),
        "--work".to_owned(),
        format!("/home/{}/no-op", args.user),
        "--out".to_owned(),
        out.display().to_string(),
    ];
    if args.fault == Some(check) {
        words.push("--keep-output".to_owned());
    }
    step(
        check,
        as_user(args, busy, check.as_str(), &words, &[]),
        "the no-op took its guards, and a moved worktree and a deleted output each took the full path, the root coming back",
    )
}

/// the line the engine prints when it falls back, without the cause that ends it.
fn fallback_marker() -> String {
    let cause = shikumi_sandbox::Cause::Platform;
    let line = shikumi_engine::Fallback(cause.clone()).to_string();
    line.strip_suffix(&cause.to_string())
        .unwrap_or(&line)
        .to_owned()
}

fn fallback(args: &GuestArgs, facts: &Facts) -> Step {
    let check = Check::SandboxFallback;
    let path = args.out.join("no-op").join("first.stderr");
    let output = vec!["no-op/first.stderr".to_owned()];
    let Ok(mut text) = std::fs::read_to_string(&path) else {
        let detail = format!("the first build left no stderr at {}", path.display());
        return Step::fail(check, &detail, Cost::default(), Vec::new());
    };
    // a build that ends prints its count of units, and one that failed first says nothing about
    // which executor it would have used.
    if !text
        .lines()
        .any(|line| line.contains(shikumi_rust::cli::UNITS))
    {
        return Step::skipped(
            check,
            "the no-op's first build didn't finish, so there's no build to judge; the no-op says why"
                .to_owned(),
        );
    }
    let marker = fallback_marker();
    if args.fault == Some(check) {
        // the planted fault: the build's word that it fell back is gone.
        text = text
            .lines()
            .filter(|line| !line.contains(&marker))
            .collect::<Vec<_>>()
            .join("\n");
    }
    let said = text.lines().filter(|line| line.contains(&marker)).count();
    match (facts.sandbox.works, said) {
        (true, 0) => Step::pass(
            check,
            "the owned sandbox started, and nothing fell back".to_owned(),
            Cost::default(),
            output,
        ),
        (false, 1) => Step::pass(
            check,
            format!(
                "the build fell back to derivations and said so once: {}",
                facts.sandbox.detail
            ),
            Cost::default(),
            output,
        ),
        (true, n) => Step::fail(
            check,
            &format!(
                "the owned sandbox starts here, but the build said {n} times that it fell back"
            ),
            Cost::default(),
            output,
        ),
        (false, n) => Step::fail(
            check,
            &format!(
                "the owned sandbox can't start here ({}), and the build said {n} times that it fell back",
                facts.sandbox.detail
            ),
            Cost::default(),
            output,
        ),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::report::{Answer, Daemon, DaemonMode, Observed};

    #[derive(Debug, Parser)]
    struct Parsed {
        #[command(flatten)]
        args: GuestArgs,
    }

    fn args(out: &Path, tests: &[&str]) -> GuestArgs {
        let mut words: Vec<String> = ["guest", "--out"].into_iter().map(str::to_owned).collect();
        words.push(out.display().to_string());
        for flag in [
            "--tools",
            "--conformance",
            "--registry",
            "--references",
            "--busybox",
            "--shikumi",
            "--bench",
            "--cargo",
            "--tool",
        ] {
            words.extend([flag.to_owned(), "/nonexistent".to_owned()]);
        }
        for test in tests {
            words.push(format!("--sandbox-test={test}"));
        }
        Parsed::parse_from(words).args
    }

    fn facts() -> Facts {
        let works = Observed {
            works: true,
            detail: String::new(),
        };
        Facts {
            distribution: String::new(),
            version: None,
            kernel: String::new(),
            nix: Answer::Version(String::new()),
            daemon: Daemon {
                mode: DaemonMode::None,
                evidence: Vec::new(),
            },
            user_namespaces: works.clone(),
            security: Vec::new(),
            sandbox: works,
            systemd: String::new(),
            daemon_unit: None,
            filesystems: Vec::new(),
            cores: 1,
        }
    }

    // a malformed or missing escape test once read as a check that doesn't apply, which the judge
    // counts as held.
    #[test]
    fn a_payload_without_its_escape_tests_fails_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let busy = Busy::new(dir.path().join("stat"));
        for tests in [&[][..], &["no-filter"][..]] {
            let step = escape(&args(dir.path(), tests), &busy, &facts());
            assert_eq!(step.outcome, Outcome::Fail, "{}", step.message);
        }
    }
}
