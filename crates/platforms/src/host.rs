//! `shikumi-platform run`: builds machines one at a time, keeps each result, and frees what each
//! build added. [the platform matrix](../../../docs/architecture/harnesses.md#the-platform-matrix)
//! says how a run goes.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal};

use crate::process;
use crate::report::{Check, Cost, Kind, MachineResult, Outcome};

#[derive(Debug, clap::Args)]
pub(crate) struct RunArgs {
    /// the flake whose `legacyPackages.<system>.platforms` holds the machines.
    #[arg(long, default_value = ".")]
    pub(crate) flake: String,
    /// where each machine's result is copied, and the run's summary written.
    #[arg(long, default_value = ".runtime/platforms")]
    pub(crate) out: PathBuf,
    /// the store's directory, whose filesystem the free-space watch reads.
    #[arg(long, default_value = "/nix/store")]
    pub(crate) store: PathBuf,
    /// the least free space, in GiB, on the filesystems of the store and of `--out`. a build that
    /// takes either below it is stopped.
    #[arg(long, default_value_t = 50)]
    pub(crate) floor_gib: u64,
    /// a shell command that frees the store paths it's given on stdin, one a line. without it,
    /// one machine runs and its paths are listed for the caller.
    #[arg(long)]
    pub(crate) free_with: Option<String>,
    /// every machine, one at a time.
    #[arg(long)]
    pub(crate) all: bool,
    /// a check each machine's run runs, again for more, in place of every check.
    #[arg(long = "check", value_parser = shikumi_closed::named::<Check>)]
    pub(crate) checks: Vec<Check>,
    /// a check each machine plants a fault in, again for more, in place of every check.
    #[arg(long = "fault", value_parser = shikumi_closed::named::<Check>)]
    pub(crate) faults: Vec<Check>,
    /// no fault boots at all, for a run that only asks what the checks show.
    #[arg(long, conflicts_with = "faults")]
    pub(crate) no_faults: bool,
    /// the machines to run, by name.
    pub(crate) machines: Vec<String>,
}

fn nix(args: &[&str]) -> Result<String, String> {
    process::output(
        shikumi_descriptors::command("nix").args(args),
        &format!("nix {}", args.join(" ")),
    )
}

/// `nix-store` with `args` and then `paths`. `--check-validity --print-invalid` exits 0 and
/// prints the invalid ones.
fn store(args: &[&str], paths: &[String]) -> Result<String, String> {
    process::output(
        shikumi_descriptors::command("nix-store")
            .args(args)
            .args(paths),
        &format!("nix-store {}", args.join(" ")),
    )
}

fn lines(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// the bytes free to an unprivileged writer on the filesystem holding `path`.
fn free_bytes(path: &Path) -> Option<u64> {
    shikumi_state::memory::space_at(path).map(|space| space.free)
}

/// what building `drv` adds: the outputs of every derivation it needs, and its own, that aren't
/// valid yet, and the derivations and sources its evaluation registered at `since` or after.
fn to_add(drv: &str, since: u64) -> Result<Vec<String>, String> {
    let requisites = lines(&store(&["--query", "--requisites"], &[drv.to_owned()])?);
    let mut info = vec!["path-info", "--json"];
    info.extend(requisites.iter().map(String::as_str));
    let evaluated = registered_since(&nix(&info)?, since)?;
    let mut added = to_build(drv)?;
    added.extend(evaluated);
    added.sort();
    added.dedup();
    Ok(added)
}

/// the outputs of every derivation `drv` needs, and `drv`'s own, that aren't valid yet.
fn to_build(drv: &str) -> Result<Vec<String>, String> {
    let derivations: Vec<String> = lines(&store(&["--query", "--requisites"], &[drv.to_owned()])?)
        .into_iter()
        .filter(|path| path.ends_with(".drv"))
        .collect();
    let outputs = lines(&store(&["--query", "--outputs"], &derivations)?);
    let sources: Vec<String> = lines(&store(&["--query", "--requisites"], &[drv.to_owned()])?)
        .into_iter()
        .filter(|path| !path.ends_with(".drv"))
        .collect();
    let candidates: Vec<String> = outputs.into_iter().chain(sources).collect();
    Ok(lines(&store(
        &["--check-validity", "--print-invalid"],
        &candidates,
    )?))
}

fn still_valid(paths: &[String]) -> Result<Vec<String>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let invalid: BTreeSet<String> = lines(&store(&["--check-validity", "--print-invalid"], paths)?)
        .into_iter()
        .collect();
    Ok(paths
        .iter()
        .filter(|path| !invalid.contains(*path))
        .cloned()
        .collect())
}

struct Built {
    result: PathBuf,
    added: Vec<String>,
    cost: Cost,
}

/// a build that didn't finish: why, and what it added all the same.
#[derive(Debug)]
struct Failed {
    message: String,
    added: Vec<String>,
}

impl Failed {
    /// a failure before the build added anything.
    fn early(message: String) -> Self {
        Self {
            message,
            added: Vec::new(),
        }
    }
}

/// the paths of `info`, `nix path-info --json`'s output, registered at `since` or after, in seconds
/// since the epoch. CppNix gives an object keyed by path and Lix an array of objects with `path`,
/// and both give `registrationTime`.
fn registered_since(info: &str, since: u64) -> Result<Vec<String>, String> {
    let value: serde_json::Value =
        serde_json::from_str(info).map_err(|error| format!("nix path-info --json: {error}"))?;
    let entries: Vec<(String, &serde_json::Value)> = match &value {
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|item| Some((item.get("path")?.as_str()?.to_owned(), item)))
            .collect(),
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(path, item)| (path.clone(), item))
            .collect(),
        _ => return Err("nix path-info --json gave neither an array nor an object".to_owned()),
    };
    Ok(entries
        .into_iter()
        .filter(|(_, item)| {
            item.get("registrationTime")
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|time| time >= since)
        })
        .map(|(path, _)| path)
        .collect())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// how `nix` names a machine's attribute of the matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Installable {
    /// the flake's output as it is.
    Attribute(String),
    /// the matrix's `override` of it, with checks or faults chosen, reached through the flake as a
    /// Git checkout.
    Expression { flake: PathBuf, overrides: String },
}

/// where the matrix is among the flake's outputs.
const ROOT: &str = "legacyPackages.x86_64-linux.platforms";

impl Installable {
    fn of(args: &RunArgs) -> Result<Self, String> {
        if args.checks.is_empty() && args.faults.is_empty() && !args.no_faults {
            return Ok(Self::Attribute(format!("{}#{ROOT}", args.flake)));
        }
        let flake = std::fs::canonicalize(&args.flake)
            .map_err(|error| format!("{}: {error}", args.flake))?;
        let list = |checks: &[Check]| {
            let names: Vec<String> = checks
                .iter()
                .map(|check| format!("\"{}\"", check.as_str()))
                .collect();
            format!("[ {} ]", names.join(" "))
        };
        let mut overrides = String::new();
        if !args.checks.is_empty() {
            overrides.push_str(&format!("checks = {}; ", list(&args.checks)));
        }
        // a fault is planted in a check the run doesn't run only when it's asked for.
        let faults = if args.faults.is_empty() && !args.no_faults {
            &args.checks
        } else {
            &args.faults
        };
        if !faults.is_empty() || args.no_faults {
            overrides.push_str(&format!("faults = {}; ", list(faults)));
        }
        Ok(Self::Expression { flake, overrides })
    }

    /// the arguments that name `attribute` of the matrix, with `suffix` after it, such as
    /// `.drvPath`.
    fn args(&self, attribute: &str, suffix: &str) -> Vec<String> {
        match self {
            Self::Attribute(root) => vec![format!("{root}.{attribute}{suffix}")],
            Self::Expression { flake, overrides } => vec![
                "--impure".to_owned(),
                "--expr".to_owned(),
                format!(
                    "((builtins.getFlake \"git+file://{}\").{ROOT}.override {{ {overrides}}}).{attribute}{suffix}",
                    flake.display()
                ),
            ],
        }
    }
}

/// the process a pid names, which is never 0, the signaller's own process group, and never a pid
/// that doesn't fit the kernel's.
fn target(pid: u32) -> Option<Pid> {
    i32::try_from(pid).ok().and_then(Pid::from_raw)
}

/// what the free-space watch saw while a build ran.
struct Watched {
    /// whether it stopped the build.
    stopped: bool,
    /// the least free space it read, in bytes.
    lowest: u64,
}

/// watches free space on `paths` until `done`, stopping `build` once it falls below `floor`.
fn watch(paths: &[PathBuf], floor: u64, build: Pid, done: &AtomicBool) -> Watched {
    let mut watched = Watched {
        stopped: false,
        lowest: u64::MAX,
    };
    while !done.load(Ordering::Acquire) {
        let free = paths
            .iter()
            .filter_map(|path| free_bytes(path))
            .min()
            .unwrap_or(u64::MAX);
        watched.lowest = watched.lowest.min(free);
        if free < floor && !watched.stopped {
            watched.stopped = rustix::process::kill_process(build, Signal::TERM).is_ok();
        }
        // free space falls no faster than a VM writes, so a look every two seconds stops a build
        // gigabytes above the floor's far side.
        shikumi_parallel::pause(Duration::from_secs(2));
    }
    watched
}

/// builds `attribute`, stopping it if free space falls below the floor, and lists what it added,
/// leaving out `listed`, an earlier build's. a build that fails lists what it added too.
fn build(
    args: &RunArgs,
    installable: &Installable,
    attribute: &str,
    listed: &[String],
) -> Result<Built, Failed> {
    let since = now_secs();
    let mut eval = vec!["eval".to_owned(), "--raw".to_owned()];
    eval.extend(installable.args(attribute, ".drvPath"));
    let eval: Vec<&str> = eval.iter().map(String::as_str).collect();
    let drv = nix(&eval).map_err(Failed::early)?.trim().to_owned();
    let mut added = to_add(&drv, since).map_err(Failed::early)?;
    added.retain(|path| !listed.contains(path));
    let fail = |message: String, added: Vec<String>| Failed { message, added };
    let started = Instant::now();
    // a machine's VM gets the cores this process may use, as the gate's builds do, and not the
    // host's `cores` setting. one build at a time, so two VMs never share the memory.
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let mut command = shikumi_descriptors::command("nix");
    command
        .args([
            "build",
            "--no-link",
            "--print-out-paths",
            "-L",
            "--max-jobs",
            "1",
            "--cores",
        ])
        .arg(cores.to_string())
        .args(installable.args(attribute, ""))
        .stdout(std::process::Stdio::piped());
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return Err(fail(format!("nix build: {error}"), added)),
    };
    // a build the watch can't watch doesn't run on unwatched: it's stopped and reaped first.
    let stop = |mut child: std::process::Child, message: String, added: Vec<String>| {
        let _ = child.kill();
        let _ = child.wait();
        Err(fail(message, added))
    };
    let Some(pid) = target(child.id()) else {
        let message = format!("nix build's pid {}", child.id());
        return stop(child, message, added);
    };
    let done = Arc::new(AtomicBool::new(false));
    let paths = vec![args.store.clone(), args.out.clone()];
    let floor = args.floor_gib << 30;
    let watching = {
        let done = done.clone();
        shikumi_parallel::thread::dedicated("free-space", move || watch(&paths, floor, pid, &done))
    };
    let watcher = match watching {
        Ok(watcher) => watcher,
        Err(error) => {
            return stop(
                child,
                format!("starting the free-space watch: {error}"),
                added,
            );
        }
    };
    let output = child
        .wait_with_output()
        .map_err(|error| format!("nix build: {error}"));
    done.store(true, Ordering::Release);
    let watched = watcher.join();
    let added = still_valid(&added).map_err(Failed::early)?;
    let output = match output {
        Ok(output) => output,
        Err(message) => return Err(fail(message, added)),
    };
    let cost = Cost {
        wall_ms: process::millis(started.elapsed()),
        cpu_ms: 0,
    };
    println!(
        "platform {attribute}: lowest free space {} GiB",
        watched.lowest >> 30
    );
    if watched.stopped {
        let message = format!(
            "{attribute}: stopped, free space fell below {} GiB; it added {} paths",
            args.floor_gib,
            added.len()
        );
        return Err(fail(message, added));
    }
    if !output.status.success() {
        let message = format!(
            "{attribute}: nix build exited {}; it added {} paths",
            output.status,
            added.len()
        );
        return Err(fail(message, added));
    }
    let result = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    Ok(Built {
        result,
        added,
        cost,
    })
}

/// which of `paths` are still in the store.
type Valid<'a> = &'a dyn Fn(&[String]) -> Result<Vec<String>, String>;

/// lists `paths` in `list` and hands them to the caller's command, one a line, and fails naming
/// any `valid` still finds in the store after it.
fn free(
    args: &RunArgs,
    what: &str,
    paths: &[String],
    list: &Path,
    valid: Valid<'_>,
) -> Result<(), String> {
    let lines: String = paths.iter().map(|path| format!("{path}\n")).collect();
    std::fs::write(list, &lines).map_err(|error| format!("{}: {error}", list.display()))?;
    let Some(free_with) = &args.free_with else {
        println!(
            "platform {what}: {} store paths added, listed in {}, left for the caller",
            paths.len(),
            list.display()
        );
        return Ok(());
    };
    let mut child = shikumi_descriptors::command("sh")
        .args(["-c", free_with])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("{free_with}: {error}"))?;
    // the pipe closes as `stdin` drops, so the command sees its input end before it's waited for.
    let written = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(lines.as_bytes()));
    let status = child.wait().map_err(|error| error.to_string())?;
    written.map_err(|error| format!("{free_with:?}'s input: {error}"))?;
    let left = valid(paths)?;
    if !status.success() || !left.is_empty() {
        return Err(format!(
            "{what}: {free_with:?} exited {status}, and {} of the {} paths it was given are still in the store",
            left.len(),
            paths.len()
        ));
    }
    Ok(())
}

/// a machine's result, once its build finished and the result was kept.
struct Kept {
    passed: bool,
    cost: Cost,
    added: Vec<String>,
}

/// the kept copy of a machine's `result` at `kept`, in place of anything there before, and the
/// result it holds, which has to name `name`.
fn keep(result: &Path, kept: &Path, name: &str) -> Result<MachineResult, String> {
    if std::fs::symlink_metadata(kept).is_ok() {
        shikumi_tree::remove_tree(kept).map_err(|error| format!("{}: {error}", kept.display()))?;
    }
    process::copy_tree(result, kept)?;
    let path = kept.join("result.json");
    let text =
        std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let result: MachineResult =
        serde_json::from_str(&text).map_err(|error| format!("{name}'s result: {error}"))?;
    if result.machine != name {
        return Err(format!(
            "{} is {}'s result, not {name}'s",
            path.display(),
            result.machine
        ));
    }
    Ok(result)
}

/// one machine's build, the kept copy of its result and its verdict.
fn machine(
    args: &RunArgs,
    installable: &Installable,
    name: &str,
    listed: &[String],
) -> Result<Kept, Failed> {
    let built = build(args, installable, &format!("results.{name}"), listed)?;
    let result = match keep(&built.result, &args.out.join(name), name) {
        Ok(result) => result,
        Err(message) => {
            return Err(Failed {
                message,
                added: built.added,
            });
        }
    };
    let lines = judge(&result);
    for line in &lines {
        println!("platform {name}: {}", line.text);
    }
    println!(
        "platform {name}: the build took {} s on the host",
        built.cost.wall_ms / 1000
    );
    Ok(Kept {
        passed: held(&lines),
        cost: result.cost,
        added: built.added,
    })
}

/// a machine's end, whatever it was: its row in `summary`, and what it added handed to the
/// caller's command. a machine that didn't finish ends the run with its message.
fn settle(
    args: &RunArgs,
    name: &str,
    attempt: Result<Kept, Failed>,
    summary: &mut String,
    valid: Valid<'_>,
) -> Result<Kept, String> {
    let list = args.out.join(format!("{name}.added"));
    match attempt {
        Ok(kept) => {
            summary.push_str(&format!(
                "{name}\t{}\t{}\t{}\n",
                verdict(kept.passed).as_str(),
                kept.cost.wall_ms / 1000,
                kept.cost.cpu_ms / 1000
            ));
            free(args, name, &kept.added, &list, valid)?;
            Ok(kept)
        }
        Err(failed) => {
            summary.push_str(&format!("{name}\tstopped\t-\t-\n"));
            let freed = free(args, name, &failed.added, &list, valid);
            Err(match freed {
                Ok(()) => failed.message,
                Err(error) => format!("{}; and {error}", failed.message),
            })
        }
    }
}

pub(crate) fn run(args: &RunArgs) -> Result<bool, String> {
    std::fs::create_dir_all(&args.out).map_err(|error| error.to_string())?;

    let names: Vec<String> = if args.all {
        serde_json::from_str(&nix(&[
            "eval",
            "--json",
            &format!("{}#{ROOT}.machines", args.flake),
            "--apply",
            "builtins.attrNames",
        ])?)
        .map_err(|error| error.to_string())?
    } else {
        args.machines.clone()
    };
    if names.is_empty() {
        return Err("name a machine, or pass --all".to_owned());
    }
    if names.len() > 1 && args.free_with.is_none() {
        return Err(
            "more than one machine frees each one's paths before the next, so it needs --free-with"
                .to_owned(),
        );
    }
    for name in &names {
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(format!("{name:?} isn't a machine's name"));
        }
    }
    let installable = Installable::of(args)?;
    let shared_list = args.out.join("shared.added");
    // what every machine shares, built first and freed last, so no machine builds it again.
    let shared = match build(args, &installable, "shared", &[]) {
        Ok(shared) => shared,
        Err(failed) => {
            free(args, "shared", &failed.added, &shared_list, &still_valid)?;
            return Err(failed.message);
        }
    };
    let mut summary = String::from("machine\toutcome\twall s\tCPU s\n");
    let mut every = true;
    let mut total = Cost::default();
    let mut ended = Ok(());
    for name in &names {
        let attempt = machine(args, &installable, name, &shared.added);
        match settle(args, name, attempt, &mut summary, &still_valid) {
            Ok(kept) => {
                every &= kept.passed;
                total = total.add(kept.cost);
            }
            Err(message) => {
                every = false;
                ended = Err(message);
                break;
            }
        }
    }
    let freed = free(args, "shared", &shared.added, &shared_list, &still_valid);
    summary.push_str(&format!(
        "all\t{}\t{}\t{}\n",
        verdict(every).as_str(),
        total.wall_ms / 1000,
        total.cpu_ms / 1000
    ));
    std::fs::write(args.out.join("summary.tsv"), &summary).map_err(|error| error.to_string())?;
    print!("{summary}");
    ended?;
    freed?;
    Ok(every)
}

/// one thing a machine's result shows, and whether it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) held: bool,
    pub(crate) text: String,
}

impl Line {
    fn new(held: bool, text: String) -> Self {
        Self { held, text }
    }
}

/// the verdict on the machine result at `path`, its lines printed: whether the machine holds.
pub(crate) fn judge_file(path: &Path) -> Result<bool, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let result: MachineResult =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    let lines = judge(&result);
    for line in &lines {
        println!("platform {}: {}", result.machine, line.text);
    }
    Ok(held(&lines))
}

/// whether every line holds.
pub(crate) fn held(lines: &[Line]) -> bool {
    lines.iter().all(|line| line.held)
}

fn verdict(held: bool) -> Outcome {
    if held { Outcome::Pass } else { Outcome::Fail }
}

/// what a machine's result shows: whether its install and run finished, each check's step, and
/// whether each planted fault failed its check. it holds where every line does.
pub(crate) fn judge(result: &MachineResult) -> Vec<Line> {
    let mut lines = Vec::new();
    if result.install.job_exit != Some(0) {
        lines.push(Line::new(
            false,
            format!(
                "the install exited {:?}; install/install.log says why",
                result.install.job_exit
            ),
        ));
    }
    match &result.report {
        None => lines.push(Line::new(false, "the run wrote no report".to_owned())),
        Some(report) => {
            for step in &report.steps {
                lines.push(Line::new(
                    step.outcome != Outcome::Fail,
                    format!(
                        "{} {}: {}",
                        step.check.as_str(),
                        step.outcome.as_str(),
                        step.message
                    ),
                ));
            }
        }
    }
    for fault in &result.faults {
        let clean_step = result
            .report
            .as_ref()
            .and_then(|report| report.steps.iter().find(|step| step.check == fault.check));
        // a check that doesn't apply to this machine has no fault to show, and its fault is skipped
        // with it. one that failed still has to show its fault.
        if clean_step.is_some_and(|step| step.outcome == Outcome::Skipped) {
            lines.push(Line::new(
                true,
                format!(
                    "the fault planted in {} doesn't apply, since the run skipped {}",
                    fault.check.as_str(),
                    fault.check.as_str()
                ),
            ));
            continue;
        }
        // a check that reports case by case shows a fault where the planted case failed with it
        // and passed without it, whatever else the run without it failed.
        let planted = (
            clean_step.and_then(|step| step.planted.as_ref()),
            fault.step.as_ref().and_then(|step| step.planted.as_ref()),
        );
        if let (Some(clean), Some(planted)) = planted {
            lines.push(
                if clean.outcome == Outcome::Pass && planted.outcome == Outcome::Fail {
                    Line::new(
                        true,
                        format!(
                            "the fault planted in {} was caught: its case {} failed with it and passed without it",
                            fault.check.as_str(),
                            planted.case
                        ),
                    )
                } else {
                    Line::new(
                        false,
                        format!(
                            "the fault planted in {} shows nothing: its case {} went the same way with it and without it",
                            fault.check.as_str(),
                            planted.case
                        ),
                    )
                },
            );
            continue;
        }
        // a check that reports case by case shows a fault only through its planted case, so one
        // whose case wasn't read on both sides shows nothing, whatever its exits were.
        if let Kind::Conformance(_) = fault.check.kind() {
            lines.push(Line::new(
                false,
                format!(
                    "the fault planted in {} shows nothing: its case wasn't read with the fault and without it",
                    fault.check.as_str()
                ),
            ));
            continue;
        }
        // a check with one outcome shows a fault only where it passed without it.
        let clean = clean_step.map(|step| step.outcome);
        lines.push(if clean != Some(Outcome::Pass) {
            Line::new(
                false,
                format!(
                    "the fault planted in {} shows nothing, since the run's own {} didn't pass",
                    fault.check.as_str(),
                    fault.check.as_str()
                ),
            )
        } else if fault.caught() {
            let message = fault.step.as_ref().map_or("", |step| step.message.as_str());
            Line::new(
                true,
                format!(
                    "the fault planted in {} was caught: {message}",
                    fault.check.as_str()
                ),
            )
        } else {
            Line::new(
                false,
                format!(
                    "the fault planted in {} wasn't caught",
                    fault.check.as_str()
                ),
            )
        });
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{
        Answer, Boot, Check, Cost, Daemon, DaemonMode, Facts, FaultRun, GuestReport, Observed,
        ResultName, ResultVersion, Step,
    };

    fn step(check: Check, outcome: Outcome) -> Step {
        Step {
            check,
            outcome,
            message: String::new(),
            cost: Cost::default(),
            output: Vec::new(),
            planted: None,
        }
    }

    fn result(clean: Outcome, fault: Outcome) -> MachineResult {
        let boot = Boot {
            job_exit: Some(0),
            cost: Cost::default(),
        };
        let observed = Observed {
            works: true,
            detail: String::new(),
        };
        MachineResult {
            schema: ResultName,
            version: ResultVersion,
            machine: "m".into(),
            distribution: "d".into(),
            route: "r".into(),
            install: boot,
            run: boot,
            report: Some(GuestReport {
                facts: Facts {
                    distribution: String::new(),
                    version: None,
                    kernel: String::new(),
                    nix: Answer::Version(String::new()),
                    daemon: Daemon {
                        mode: DaemonMode::None,
                        evidence: Vec::new(),
                    },
                    user_namespaces: observed.clone(),
                    security: Vec::new(),
                    sandbox: observed,
                    systemd: String::new(),
                    daemon_unit: None,
                    filesystems: Vec::new(),
                    cores: 1,
                },
                steps: vec![step(Check::NoOp, clean)],
            }),
            faults: vec![FaultRun {
                check: Check::NoOp,
                boot: Some(boot),
                step: Some(step(Check::NoOp, fault)),
            }],
            cost: Cost::default(),
        }
    }

    fn args(out: &Path, free_with: Option<String>) -> RunArgs {
        RunArgs {
            flake: ".".to_owned(),
            out: out.to_owned(),
            store: PathBuf::from("/nix/store"),
            floor_gib: 50,
            free_with,
            all: false,
            checks: Vec::new(),
            faults: Vec::new(),
            no_faults: false,
            machines: Vec::new(),
        }
    }

    fn none_left(_: &[String]) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }

    fn written(dir: &Path, result: &MachineResult) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("result.json"),
            shikumi_contract::render_json(result),
        )
        .unwrap();
    }

    // a second run into the same --out once copied its result inside the first's and read the
    // first's verdict.
    #[test]
    fn a_kept_result_replaces_the_last_and_names_its_machine() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = result(Outcome::Pass, Outcome::Fail);
        old.cost.wall_ms = 1;
        let mut new = result(Outcome::Fail, Outcome::Fail);
        new.cost.wall_ms = 2;
        let kept = dir.path().join("m");
        written(&kept, &old);
        written(&dir.path().join("built"), &new);
        let read = keep(&dir.path().join("built"), &kept, "m").unwrap();
        assert_eq!(read.cost.wall_ms, 2, "the last run's result was read");
        let error = keep(
            &dir.path().join("built"),
            &dir.path().join("other"),
            "other",
        )
        .expect_err("another machine's result was kept as this one's");
        assert!(error.contains("not other's"), "{error}");
    }

    // a build stopped for free space once listed and freed nothing of what it added.
    #[test]
    fn a_machine_that_didn_t_finish_still_lists_and_frees_what_it_added() {
        let dir = tempfile::tempdir().unwrap();
        let freed = dir.path().join("freed");
        let args = args(dir.path(), Some(format!("cat > '{}'", freed.display())));
        let attempt = Err(Failed {
            message: "machines.m: stopped".to_owned(),
            added: vec!["/nix/store/a-x".to_owned(), "/nix/store/b-y".to_owned()],
        });
        let mut summary = String::new();
        let ended = settle(&args, "m", attempt, &mut summary, &none_left);
        assert!(ended.is_err());
        assert_eq!(
            std::fs::read_to_string(&freed).unwrap(),
            "/nix/store/a-x\n/nix/store/b-y\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("m.added")).unwrap(),
            "/nix/store/a-x\n/nix/store/b-y\n"
        );
        assert!(summary.starts_with("m\tstopped"), "{summary}");
    }

    // a command that reads its paths a line at a time once never saw the last one.
    #[test]
    fn the_free_command_reads_every_path_as_a_line() {
        let dir = tempfile::tempdir().unwrap();
        let freed = dir.path().join("freed");
        let command = format!(
            "while read -r path; do echo \"$path\" >> '{}'; done",
            freed.display()
        );
        let args = args(dir.path(), Some(command));
        let paths = vec!["/nix/store/a-x".to_owned(), "/nix/store/b-y".to_owned()];
        free(&args, "m", &paths, &dir.path().join("m.added"), &none_left).unwrap();
        assert_eq!(std::fs::read_to_string(&freed).unwrap().lines().count(), 2);
    }

    // a check that doesn't apply here, such as the socket where there's no daemon, has a fault
    // that can only show nothing, and once failed the machine for good.
    #[test]
    fn a_fault_in_a_check_the_run_skipped_doesn_t_apply() {
        let mut result = result(Outcome::Skipped, Outcome::Skipped);
        result.faults[0].boot = None;
        result.faults[0].step = None;
        let lines = judge(&result);
        assert!(held(&lines), "{lines:?}");
        assert!(
            lines.iter().any(|line| line.text.contains("doesn't apply")),
            "{lines:?}"
        );
    }

    // a build of one machine alone once passed whatever its verdict.
    #[test]
    fn a_failing_result_fails_its_judge() {
        let dir = tempfile::tempdir().unwrap();
        written(dir.path(), &result(Outcome::Fail, Outcome::Fail));
        assert!(!judge_file(&dir.path().join("result.json")).unwrap());
        written(dir.path(), &result(Outcome::Pass, Outcome::Fail));
        assert!(judge_file(&dir.path().join("result.json")).unwrap());
    }

    #[test]
    fn checks_chosen_without_faults_plant_faults_in_those_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut args = args(dir.path(), None);
        args.checks = vec![Check::Registry];
        let Installable::Expression { overrides, .. } = Installable::of(&args).unwrap() else {
            panic!("chosen checks build the override");
        };
        assert_eq!(
            overrides,
            "checks = [ \"registry\" ]; faults = [ \"registry\" ]; "
        );
    }

    fn texts(result: &MachineResult) -> Vec<String> {
        judge(result).into_iter().map(|line| line.text).collect()
    }

    // the build's pid is what the watch signals, so a pid that names the signaller's own
    // process group, or one past the kernel's, is never one.
    #[test]
    fn a_pid_of_zero_or_past_the_kernel_s_is_never_a_target() {
        assert!(target(0).is_none());
        assert!(target(u32::MAX).is_none());
        assert!(target(1 << 31).is_none());
        assert!(target(42).is_some());
    }

    #[test]
    fn a_line_that_doesn_t_hold_fails_the_machine() {
        assert!(held(&[Line::new(true, "a".into())]));
        assert!(!held(&[
            Line::new(true, "a".into()),
            Line::new(false, "b".into())
        ]));
        assert_eq!(verdict(true).as_str(), "pass");
        assert_eq!(verdict(false).as_str(), "fail");
    }

    // a run with checks or faults chosen reaches the matrix through its override, and one without
    // through the flake's output.
    #[test]
    fn the_installable_names_the_attribute_either_way() {
        let attribute = Installable::Attribute(format!(".#{ROOT}"));
        assert_eq!(
            attribute.args("machines.m", ".drvPath"),
            vec![format!(".#{ROOT}.machines.m.drvPath")]
        );
        let expression = Installable::Expression {
            flake: PathBuf::from("/repo"),
            overrides: "faults = [ ]; ".to_owned(),
        };
        let args = expression.args("shared", "");
        assert_eq!(&args[..2], ["--impure", "--expr"]);
        assert!(
            args[2].ends_with(&format!("{ROOT}.override {{ faults = [ ]; }}).shared")),
            "{args:?}"
        );
    }

    fn planted(outcome: Outcome) -> Option<crate::report::Planted> {
        Some(crate::report::Planted {
            case: "no-inputs".into(),
            outcome,
        })
    }

    // a conformance check can fail on cases of its own while the planted case still shows the
    // fault: it failed in the fault's boot and passed in the clean run.
    #[test]
    fn a_planted_case_that_fails_only_with_the_fault_is_caught() {
        let mut result = result(Outcome::Fail, Outcome::Fail);
        let report = result.report.as_mut().unwrap();
        report.steps[0].check = Check::ConformanceCli;
        report.steps[0].planted = planted(Outcome::Pass);
        result.faults[0].check = Check::ConformanceCli;
        let fault = result.faults[0].step.as_mut().unwrap();
        fault.check = Check::ConformanceCli;
        fault.planted = planted(Outcome::Fail);
        let lines = texts(&result);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("was caught: its case no-inputs failed with it")),
            "{lines:?}"
        );
        let report = result.report.as_mut().unwrap();
        report.steps[0].planted = planted(Outcome::Fail);
        let (passed, lines) = (held(&judge(&result)), texts(&result));
        assert!(!passed);
        assert!(
            lines.iter().any(|line| line.contains("went the same way")),
            "{lines:?}"
        );
    }

    // a conformance check whose report wasn't read has no planted case, and its fault once counted
    // as caught by its exit alone.
    #[test]
    fn a_conformance_fault_without_its_planted_case_shows_nothing() {
        let mut result = result(Outcome::Pass, Outcome::Fail);
        let report = result.report.as_mut().unwrap();
        report.steps[0].check = Check::ConformanceCli;
        result.faults[0].check = Check::ConformanceCli;
        result.faults[0].step.as_mut().unwrap().check = Check::ConformanceCli;
        let (passed, lines) = (held(&judge(&result)), texts(&result));
        assert!(!passed, "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|line| line.contains("its case wasn't read")),
            "{lines:?}"
        );
    }

    // a no-op fault once counted as caught although the run's own no-op had failed the same way.
    #[test]
    fn a_fault_in_a_check_that_already_failed_shows_nothing() {
        let (passed, lines) = (
            held(&judge(&result(Outcome::Fail, Outcome::Fail))),
            texts(&result(Outcome::Fail, Outcome::Fail)),
        );
        assert!(!passed);
        assert!(
            lines.iter().any(|line| line.contains("shows nothing")),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("was caught")),
            "{lines:?}"
        );
    }

    #[test]
    fn a_fault_caught_where_its_check_passes_counts() {
        let (passed, lines) = (
            held(&judge(&result(Outcome::Pass, Outcome::Fail))),
            texts(&result(Outcome::Pass, Outcome::Fail)),
        );
        assert!(passed, "{lines:?}");
        assert!(
            lines.iter().any(|line| line.contains("was caught")),
            "{lines:?}"
        );
    }
}
