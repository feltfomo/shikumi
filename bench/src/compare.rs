//! one crate's rustc under Cargo and under `shikumi build`, side by side: the workspace built cold
//! by each, an edit made in both, and the edit's build of each followed by the call counter, which
//! records the crate's rustc process: its arguments, environment and working directory, what it
//! saw mounted, and every file it created, renamed or removed. rustc does the same work given the
//! same inputs, so whatever differs between the two is what each tool gave it, and the comparison
//! names every difference.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use shikumi_sandbox::count::{Followed, Operation};

use crate::backend::{self, Session, Shikumi};
use crate::baseline::{self, CargoTools, Isolation};
use crate::record::Scenario;
use shikumi_fixtures::rust_workspace::{Edit, Edits, RustWorkspace};

/// what to compare: the workspace, the edit made before the followed builds, and the crate whose
/// rustc is followed, by the name rustc is given in `--crate-name`.
#[derive(Debug)]
pub struct Comparing {
    pub workspace: RustWorkspace,
    pub edit: Edit,
    pub crate_name: String,
    pub shikumi: Shikumi,
    /// the Cargo and rustc Cargo's side builds with, the Shikumi build's toolchain's.
    pub cargo: CargoTools,
    pub work_dir: PathBuf,
    /// the memory filesystem the builds' memory root is on, which the comparison's end sweeps.
    pub memory: PathBuf,
}

/// builds the workspace cold with each tool, makes the edit in both copies, follows the edit's
/// build of each, and gives the comparison. everything Shikumi's builds added to the store goes,
/// with Shikumi's copy, once it's read or the comparison failed.
pub async fn compare(comparing: &Comparing) -> Result<String, String> {
    let dir = &comparing.work_dir;
    let (cargo_tree, shikumi_tree) = (dir.join("cargo"), dir.join("shikumi"));
    let rendered = comparing.workspace.render();
    for tree in [&cargo_tree, &shikumi_tree] {
        let (writing, rendered) = (tree.clone(), rendered.clone());
        shikumi_parallel::start_blocking(move || rendered.write_new(&writing))
            .await
            .expect("writing a workspace doesn't panic")
            .map_err(|e| format!("writing the workspace: {e}"))?;
        crate::bar::repository(tree).await?;
    }
    let session = Session::open(&comparing.shikumi, dir).await?;
    for tree in [&cargo_tree, &shikumi_tree] {
        session.lock(tree).await?;
    }
    let canonical = shikumi_tree.clone();
    let shikumi_root = shikumi_parallel::blocking(move || std::fs::canonicalize(canonical))
        .await
        .map_err(|e| e.to_string())?;
    let isolation = Isolation::new(dir, None, std::env::vars_os())
        .map_err(|e| e.to_string())?
        .with_tools(&comparing.cargo);
    let selection = comparing.shikumi.selection;
    let state = dir.join("state");
    let (cold_trace, edit_trace) = (dir.join("cold.jsonl"), dir.join("edit.jsonl"));
    let mut ran = crate::store::Ran {
        worktrees: vec![shikumi_root.clone()],
        traces: vec![cold_trace.clone(), edit_trace.clone()],
        ..crate::store::Ran::sweeping(&comparing.memory)
    };
    let compared = async {
        {
            let (cargo, tree, isolation) = (
                comparing.cargo.cargo.clone(),
                cargo_tree.clone(),
                isolation.clone(),
            );
            shikumi_parallel::start_blocking(move || {
                baseline::build(
                    &cargo,
                    &tree,
                    selection,
                    true,
                    Scenario::Cold,
                    &isolation,
                    false,
                )
            })
            .await
            .expect("a Cargo build doesn't panic")
            .map_err(|e| e.to_string())?;
        }
        backend::build(
            &comparing.shikumi,
            &shikumi_root,
            shikumi_trace::Executor::OwnedSandbox,
            &state,
            Some(&cold_trace),
            false,
            None,
        )
        .await?;
        let patch = comparing.workspace.patch(comparing.edit, Edits::default());
        for tree in [&cargo_tree, &shikumi_tree] {
            let (to, contents) = (tree.join(&patch.path), patch.contents.clone());
            shikumi_parallel::blocking(move || std::fs::write(to, contents))
                .await
                .map_err(|e| format!("making the edit: {e}"))?;
        }
        let name = comparing.crate_name.clone();
        let follow = move |args: &[String]| picks(args, &name);
        let cargo = {
            let (cargo, tree, isolation, follow) = (
                comparing.cargo.cargo.clone(),
                cargo_tree.clone(),
                isolation.clone(),
                follow.clone(),
            );
            shikumi_parallel::start_blocking(move || {
                baseline::traced(
                    &cargo,
                    &tree,
                    selection,
                    &isolation,
                    Scenario::PublicSignatureEdit,
                    follow,
                )
            })
            .await
            .expect("a Cargo build doesn't panic")
            .map_err(|e| e.to_string())?
        };
        let shikumi = backend::traced(
            &comparing.shikumi,
            &shikumi_root,
            &state,
            &edit_trace,
            follow,
        )
        .await?;
        ran.added = backend::added_by(&cold_trace).await?;
        ran.added.extend(backend::added_by(&edit_trace).await?);
        Ok(render(&comparing.crate_name, &cargo, &shikumi))
    }
    .await;
    let compared = crate::store::end_job(&shikumi_tree, compared, ran).await?;
    session.close().await?;
    Ok(compared)
}

/// whether `args` are a rustc compiling the crate `name`, or the Rust builder that starts it,
/// which moves rustc's outputs into place once it exits and so writes what rustc doesn't.
fn picks(args: &[String], name: &str) -> bool {
    let program = args
        .first()
        .and_then(|program| Path::new(program).file_name())
        .map(|program| program.to_string_lossy().into_owned());
    matches!(program.as_deref(), Some("rustc" | "shikumi-rust-builder"))
        && args
            .windows(2)
            .any(|pair| pair[0] == "--crate-name" && pair[1] == name)
}

/// a counted call's place in the comparison: who made it, what it was, and the directory its
/// path is in.
type Touched = (String, Operation, String);

/// what's compared of one side: every followed process of the crate, together.
#[derive(Debug, Default)]
struct Side {
    args: BTreeSet<String>,
    env: BTreeMap<String, String>,
    cwds: BTreeSet<String>,
    /// how many calls named a path in each directory, by program and operation.
    touched: BTreeMap<Touched, usize>,
    /// each directory's mount, from the longest mount point above it.
    filesystems: BTreeMap<String, String>,
    /// each program's first and last counted call, from the trace's start.
    spans: BTreeMap<String, (Duration, Duration)>,
    /// each followed process's program, in the order they were followed.
    programs: Vec<String>,
}

fn side(followed: &[Followed]) -> Side {
    let mut side = Side::default();
    for process in followed {
        side.programs.push(process.program.clone());
        side.args.extend(process.args.iter().skip(1).cloned());
        for variable in &process.env {
            let (name, value) = variable.split_once('=').unwrap_or((variable, ""));
            side.env.insert(name.to_owned(), value.to_owned());
        }
        side.cwds.insert(process.cwd.clone());
        for call in &process.calls {
            let span = side
                .spans
                .entry(process.program.clone())
                .or_insert((call.at, call.at));
            span.0 = span.0.min(call.at);
            span.1 = span.1.max(call.at);
            for path in &call.paths {
                let directory = Path::new(path)
                    .parent()
                    .map_or_else(|| path.clone(), |parent| parent.display().to_string());
                // the mount a directory is on, by the longest mount point above it: two binds
                // of one filesystem are two mounts, which a hard link or a rename can't cross.
                let filesystem = process
                    .mounts
                    .iter()
                    .filter(|(point, _)| Path::new(&directory).starts_with(point))
                    .max_by_key(|(point, _)| point.len())
                    .map_or_else(
                        || "unknown".to_owned(),
                        |(point, kind)| format!("{kind} mounted at {point}"),
                    );
                side.filesystems.insert(directory.clone(), filesystem);
                *side
                    .touched
                    .entry((process.program.clone(), call.operation, directory))
                    .or_default() += 1;
            }
        }
    }
    side
}

/// the comparison: every argument, variable, working directory and touched directory that
/// differs between the two, the calls each followed program made, by operation and directory,
/// with the directory's mount, and how long each program's calls went on.
pub fn render(crate_name: &str, cargo: &[Followed], shikumi: &[Followed]) -> String {
    let shikumi_processes = shikumi;
    let (cargo, shikumi) = (side(cargo), side(shikumi));
    let mut out = format!(
        "followed for {crate_name}: under cargo {}; under shikumi {}\n",
        cargo.programs.join(", "),
        shikumi.programs.join(", ")
    );
    out.push_str("\narguments only under cargo:\n");
    for arg in cargo.args.difference(&shikumi.args) {
        out.push_str(&format!("  {arg}\n"));
    }
    out.push_str("\narguments only under shikumi:\n");
    for arg in shikumi.args.difference(&cargo.args) {
        out.push_str(&format!("  {arg}\n"));
    }
    out.push_str("\nenvironment that differs (cargo | shikumi):\n");
    let names: BTreeSet<&String> = cargo.env.keys().chain(shikumi.env.keys()).collect();
    for name in names {
        // a variable only one side has is named without its value: the caller's environment
        // reaches Cargo's rustc whole, its secrets with it.
        match (cargo.env.get(name), shikumi.env.get(name)) {
            (Some(ours), Some(theirs)) if ours != theirs => {
                out.push_str(&format!("  {name}: {ours} | {theirs}\n"));
            }
            (Some(_), None) => out.push_str(&format!("  {name}: (set) | (unset)\n")),
            (None, Some(_)) => out.push_str(&format!("  {name}: (unset) | (set)\n")),
            _ => {}
        }
    }
    out.push_str(&format!(
        "\nworking directory: {} | {}\n",
        cargo.cwds.iter().cloned().collect::<Vec<_>>().join(", "),
        shikumi.cwds.iter().cloned().collect::<Vec<_>>().join(", ")
    ));
    out.push_str(
        "\ncalls by program, operation and directory, every link followed (cargo | shikumi), \
         with the mount the directory is on:\n",
    );
    let keys: BTreeSet<&Touched> = cargo.touched.keys().chain(shikumi.touched.keys()).collect();
    for key in keys {
        let (program, operation, directory) = key;
        let filesystem = shikumi
            .filesystems
            .get(directory)
            .or_else(|| cargo.filesystems.get(directory))
            .map_or("unknown", String::as_str);
        out.push_str(&format!(
            "  {program} {operation} {directory} [{filesystem}]: {} | {}\n",
            cargo.touched.get(key).copied().unwrap_or(0),
            shikumi.touched.get(key).copied().unwrap_or(0),
        ));
    }
    out.push_str(&after_rustc(shikumi_processes));
    for (name, side) in [("cargo", &cargo), ("shikumi", &shikumi)] {
        let mut totals: BTreeMap<(&str, Operation), usize> = BTreeMap::new();
        for ((program, operation, _), count) in &side.touched {
            *totals.entry((program.as_str(), *operation)).or_default() += count;
        }
        let totals: Vec<String> = totals
            .into_iter()
            .map(|((program, operation), count)| format!("{program} {operation} {count}"))
            .collect();
        out.push_str(&format!("\n{name} totals: {}\n", totals.join(", ")));
        for (program, (first, last)) in &side.spans {
            out.push_str(&format!(
                "  {program}'s counted calls from {:.1} to {:.1} ms\n",
                first.as_secs_f64() * 1e3,
                last.as_secs_f64() * 1e3
            ));
        }
    }
    out
}

/// every call a program other than rustc made after rustc's last one, with how long after it,
/// which is the work a unit's slot holds once its compile is done.
fn after_rustc(followed: &[Followed]) -> String {
    let Some(last) = followed
        .iter()
        .filter(|process| process.program == "rustc")
        .flat_map(|process| process.calls.iter().map(|call| call.at))
        .max()
    else {
        return String::new();
    };
    let mut out = String::from("\ncalls after rustc's last, by milliseconds after it:\n");
    let mut after: Vec<(&str, &shikumi_sandbox::count::Call)> = followed
        .iter()
        .filter(|process| process.program != "rustc")
        .flat_map(|process| {
            process
                .calls
                .iter()
                .filter(|call| call.at > last)
                .map(|call| (process.program.as_str(), call))
        })
        .collect();
    after.sort_by_key(|(_, call)| call.at);
    for (program, call) in after {
        out.push_str(&format!(
            "  +{:.2} {program} {} {}\n",
            (call.at - last).as_secs_f64() * 1e3,
            call.operation,
            call.paths.join(" ")
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use shikumi_sandbox::count::Call;

    use super::*;

    fn process(
        program: &str,
        args: &[&str],
        env: &[&str],
        cwd: &str,
        calls: &[(Operation, &str)],
    ) -> Followed {
        Followed {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env: env.iter().map(|var| (*var).to_owned()).collect(),
            cwd: cwd.to_owned(),
            mounts: vec![
                ("/".to_owned(), "btrfs".to_owned()),
                ("/build".to_owned(), "tmpfs".to_owned()),
            ],
            program: program.to_owned(),
            calls: calls
                .iter()
                .zip(1..)
                .map(|((operation, path), at)| Call {
                    operation: *operation,
                    paths: vec![(*path).to_owned()],
                    at: Duration::from_millis(at),
                })
                .collect(),
        }
    }

    // every argument, variable, working directory and touched directory that differs between
    // the two sides is named, each found by walking the two sides independently of the renderer,
    // a copy the builder makes after rustc among them.
    #[test]
    fn every_difference_between_the_two_sides_is_named() {
        let cargo = [process(
            "rustc",
            &[
                "rustc",
                "--crate-name",
                "c1",
                "-Cincremental=/t/incr",
                "--out-dir",
                "/t/deps",
            ],
            &["CARGO_PKG_NAME=c1", "ONLY_CARGO=1", "SHARED=a"],
            "/w",
            &[
                (Operation::Create, "/t/deps/a.o"),
                (Operation::Rename, "/t/incr/s/x"),
            ],
        )];
        let shikumi = [
            process(
                "rustc",
                &["rustc", "--crate-name", "c1", "-Cincremental=/build/incr"],
                &["CARGO_PKG_NAME=c1", "ONLY_SHIKUMI=1", "SHARED=b"],
                "/build/source",
                &[
                    (Operation::Create, "/build/incr/s/a.o"),
                    (Operation::Create, "/build/incr/s/b.o"),
                ],
            ),
            process(
                "shikumi-rust-builder",
                &["shikumi-rust-builder", "--crate-name", "c1"],
                &[],
                "/build",
                &[(Operation::Create, "/out/lib.rlib")],
            ),
        ];
        let shown = render("c1", &cargo, &shikumi);
        let (a, b) = (side(&cargo), side(&shikumi));
        for arg in a.args.symmetric_difference(&b.args) {
            assert!(
                shown.contains(&format!("  {arg}\n")),
                "argument {arg} unreported:\n{shown}"
            );
        }
        for name in a.env.keys().chain(b.env.keys()) {
            if a.env.get(name) != b.env.get(name) {
                assert!(
                    shown.contains(&format!("  {name}: ")),
                    "variable {name} unreported:\n{shown}"
                );
            }
        }
        for cwd in a.cwds.symmetric_difference(&b.cwds) {
            assert!(
                shown.contains(cwd.as_str()),
                "working directory {cwd} unreported:\n{shown}"
            );
        }
        for key in a.touched.keys().chain(b.touched.keys()) {
            if a.touched.get(key) != b.touched.get(key) {
                let (program, operation, directory) = key;
                assert!(
                    shown.contains(&format!("  {program} {operation} {directory} [")),
                    "{program}'s {operation} in {directory} unreported:\n{shown}"
                );
            }
        }
        assert!(
            shown.contains("  shikumi-rust-builder creates /out [btrfs mounted at /]: 0 | 1"),
            "the builder's copy after rustc wasn't shown:\n{shown}"
        );
        assert!(
            shown.contains("shikumi-rust-builder's counted calls from 1.0 to 1.0 ms"),
            "{shown}"
        );
        assert!(
            !shown.contains("CARGO_PKG_NAME"),
            "an equal variable was reported:\n{shown}"
        );
        assert!(
            !shown.contains("ONLY_CARGO: 1"),
            "a one-sided variable's value was shown:\n{shown}"
        );
    }

    // a rustc compiling the named crate is followed, and so is the builder that starts it, and
    // nothing else.
    #[test]
    fn the_named_crate_s_rustc_and_its_builder_are_picked() {
        let args = |list: &[&str]| list.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert!(picks(&args(&["/x/bin/rustc", "--crate-name", "c1"]), "c1"));
        assert!(picks(
            &args(&["/x/bin/shikumi-rust-builder", "--crate-name", "c1"]),
            "c1"
        ));
        assert!(!picks(
            &args(&["/x/bin/rustc", "--crate-name", "c10"]),
            "c1"
        ));
        assert!(!picks(&args(&["/x/bin/cc", "--crate-name", "c1"]), "c1"));
    }
}
