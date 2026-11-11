//! the Rust backend measured through the product: `shikumi build` run on a generated workspace,
//! timed from outside as the Cargo baseline times `cargo`, one cold record per build. it's the one
//! path from a real build to a record.
//!
//! each iteration generates its own workspace, from the run's seed plus the iteration, so its
//! sources and outputs are new to the store and every unit runs, and gives the command a state
//! directory of its own, so no action index from another build stands in for one. what the record
//! says comes from what the command left: its trace for the buckets and which units ran, its
//! state database for each unit's output, and the store for those outputs' sizes. an untimed
//! build of the same workspace by the other executor, with its own state, is the reference the
//! outputs are checked against.

use std::collections::BTreeSet;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};

use shikumi_contract::{Identifier, Sha256, Text};
use shikumi_derivation::StoreDir;
use shikumi_rust::{Selection, Toolchain};
use shikumi_state::{Database, StateDir};
use shikumi_trace::{Executor, Line, Outcome as UnitOutcome, Run, Trace, monotonic_ns, unix_ms};
use shikumi_transport::{CliStore, Endpoint, StoreTransport, WorkerStore};

use crate::fixture::rust_workspace::{RustWorkspace, RustWorkspaceParams};
use crate::measure::machine_cpu;
use crate::record::{
    Candidate, Cpu, CpuScope, Fixture, Identity, Machine, Mechanism, NixEnvironment, Outcome,
    Record, RecordParts, RunIdentity, Scenario, Transport, Warm,
};
use crate::steps;

/// what a backend measurement runs.
#[derive(Debug, Clone)]
pub struct Backend {
    /// the first iteration's seed; each later one adds its number.
    pub seed: u64,
    pub params: RustWorkspaceParams,
    pub selection: Selection,
    pub executor: Executor,
    pub iterations: u32,
    /// the `shikumi` command, which finds its toolchain as it would for a user.
    pub shikumi: PathBuf,
    /// the toolchain directory, whose cargo writes each workspace's lock before the timer starts.
    pub toolchain: PathBuf,
    pub slots: NonZeroUsize,
    pub socket: PathBuf,
    pub work_dir: PathBuf,
    pub machine: Machine,
    pub environment: NixEnvironment,
    pub run: RunIdentity,
}

/// one `shikumi build` as it was timed.
struct Timed {
    started_at_unix_ms: u64,
    start_ns: u64,
    wall_time_ns: u64,
    user_ns: u64,
    system_ns: u64,
}

pub async fn measure(
    backend: &Backend,
    write: &mut dyn FnMut(&Record) -> Result<(), String>,
) -> Result<(), String> {
    let dir = StoreDir::default();
    let toolchain = Toolchain::from_links(&backend.toolchain, &dir).map_err(|e| e.to_string())?;
    let cli = CliStore::connect(dir.clone(), &backend.work_dir)
        .await
        .map_err(|e| format!("finding the Nix on the PATH: {e}"))?;
    let store = WorkerStore::connect(
        Endpoint::Socket(backend.socket.clone()),
        dir.clone(),
        NonZeroUsize::MIN,
    )
    .await
    .map_err(|e| format!("connecting to {}: {e}", backend.socket.display()))?;
    let trust = store.trust().await.map_err(|e| e.to_string())?;
    let nix = crate::nix::implementation(
        cli.implementation(),
        backend.environment,
        crate::nix::settings()?,
        trust,
    )?;
    let mechanism = match backend.executor {
        Executor::OwnedSandbox => Mechanism::OwnedSandbox,
        Executor::Derivation => Mechanism::DerivationPerUnit,
    };
    // the command and the harness are one workspace's, at the record's commit.
    let version = Text::new(env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?;
    for iteration in 0..backend.iterations {
        let seed = backend.seed + u64::from(iteration);
        let workspace =
            RustWorkspace::generate(seed, backend.params.clone()).map_err(|e| e.to_string())?;
        let rendered = workspace.render();
        let run_dir = backend.work_dir.join(format!("seed-{seed}"));
        let root = run_dir.join("ws");
        let digest = rendered.digest();
        tokio::task::spawn_blocking({
            let root = root.clone();
            move || rendered.write_new(&root)
        })
        .await
        .expect("writing a workspace doesn't panic")
        .map_err(|e| format!("writing the workspace to {}: {e}", root.display()))?;
        lock(&toolchain, &root).await?;
        let root = tokio::fs::canonicalize(&root)
            .await
            .map_err(|e| e.to_string())?;
        let trace_path = run_dir.join("trace.jsonl");
        let state = run_dir.join("state");
        let timed = build(backend, &root, backend.executor, &state, Some(&trace_path)).await?;
        // counted before the reference build, which leaves sessions of its own when it's owned.
        let work_products = tokio::task::spawn_blocking({
            let sessions = shikumi_rust::sessions_dir(&root);
            move || work_products(&sessions)
        })
        .await
        .expect("counting files doesn't panic")
        .map_err(|e| format!("counting the build's work products: {e}"))?;
        let reference_state = run_dir.join("reference-state");
        let other = match backend.executor {
            Executor::OwnedSandbox => Executor::Derivation,
            Executor::Derivation => Executor::OwnedSandbox,
        };
        build(backend, &root, other, &reference_state, None).await?;

        let text = tokio::fs::read_to_string(&trace_path)
            .await
            .map_err(|e| format!("reading {}: {e}", trace_path.display()))?;
        let lines = shikumi_trace::read(&text).map_err(|e| e.to_string())?;
        let (trace, ran) = rebuild(&lines, &timed, backend.executor)?;
        let steps = steps::of(trace).map_err(|e| e.to_string())?;
        let crates: Vec<&str> = workspace
            .crate_graph()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let built = crates_built(&crates, &ran);
        let (entries, families, reference) = tokio::task::spawn_blocking(move || {
            let entries = outputs(&state)?;
            let families = families(&state, &entries)?;
            Ok::<_, String>((entries, families, outputs(&reference_state)?))
        })
        .await
        .expect("reading a state database doesn't panic")?;
        let warm = warm_state(&lines, &families, work_products);
        let produced: Vec<_> = entries.iter().map(|(_, output)| output.clone()).collect();
        let infos = store
            .query_path_info(&produced)
            .await
            .map_err(|e| e.to_string())?;
        let source_bytes = tokio::task::spawn_blocking({
            let (root, names) = (
                root.clone(),
                crates
                    .iter()
                    .map(|&name| name.to_owned())
                    .collect::<Vec<_>>(),
            );
            move || {
                names.iter().try_fold(0, |sum, name| {
                    Ok::<_, String>(
                        sum + shikumi_rust::source_bytes(&root.join("crates").join(name), &root)
                            .map_err(|e| e.to_string())?,
                    )
                })
            }
        })
        .await
        .expect("reading the workspace doesn't panic")?;
        let units = workspace.params().unit_count();
        let record = Record::new(RecordParts {
            started_at_unix_ms: timed.started_at_unix_ms,
            machine: backend.machine.clone(),
            nix: Some(nix.clone()),
            candidate: Candidate {
                name: Identifier::new("shikumi").expect("a literal identifier"),
                version: version.clone(),
                mechanism,
            },
            run: backend.run.clone(),
            transport: Some(Transport::DaemonSocket),
            fixture: Fixture::RustWorkspace {
                seed,
                parameters: backend.params.clone(),
                digest,
            },
            scenario: Scenario::Cold,
            selection: Some(backend.selection),
            incremental: Some(warm.is_some()),
            iteration,
            slots: Some(
                NonZeroU32::new(u32::try_from(backend.slots.get()).unwrap_or(u32::MAX))
                    .expect("a slot count above zero fits"),
            ),
            wall_time_ns: timed.wall_time_ns,
            cpu: Cpu {
                scope: CpuScope::Machine,
                user_ns: timed.user_ns,
                system_ns: timed.system_ns,
            },
            buckets: steps.buckets,
            covered_ns: steps.covered_ns,
            outcome: Outcome::Build {
                built,
                skipped: units - built,
                expected_built: units,
                source_bytes_sent: source_bytes,
                output_bytes_sent: infos.iter().map(|info| info.nar_size).sum(),
                identity: Identity::Compared {
                    outputs: identity(&entries),
                    reference: identity(&reference),
                },
                warm,
            },
            store_valid_paths: None,
        })
        .map_err(|e| e.to_string())?;
        write(&record)?;
    }
    store.close().await.map_err(|e| e.to_string())
}

/// what a build's units started from, as the build recorded it: incremental when any output is
/// in the incremental family, which only a unit with a session builds in, and seeded as many times
/// as its trace says a unit started from an earlier session. none when no unit was incremental.
fn warm_state(
    lines: &[Line],
    families: &[Option<shikumi_contract::Family>],
    work_products: u32,
) -> Option<Warm> {
    let incremental = shikumi_rust::RustFamily::DevIncremental.as_str();
    if !families
        .iter()
        .flatten()
        .any(|family| family.as_str() == incremental)
    {
        return None;
    }
    let seeded = lines
        .iter()
        .filter(|line| {
            matches!(
                line,
                Line::Unit(unit) if matches!(
                    unit.outcome,
                    UnitOutcome::Ran {
                        run: Run::OwnedSandbox { seeded: true, .. },
                        ..
                    }
                )
            )
        })
        .count();
    Some(Warm {
        seeded: u32::try_from(seeded).unwrap_or(u32::MAX),
        work_products,
        reused: 0,
    })
}

/// the output family each of `entries`' outputs was recorded in, in their order.
fn families(
    state: &Path,
    entries: &[(shikumi_derivation::StorePath, shikumi_derivation::StorePath)],
) -> Result<Vec<Option<shikumi_contract::Family>>, String> {
    let database =
        Database::open(&StateDir::in_state_home(state).database()).map_err(|e| e.to_string())?;
    let records = database
        .read(|read| read.outputs(entries.iter().map(|(_, output)| output)))
        .map_err(|e| e.to_string())?;
    Ok(entries
        .iter()
        .map(|(_, output)| {
            records
                .get(output)
                .and_then(|record| record.facts.family.clone())
        })
        .collect())
}

/// the object files in the sessions a build kept under `sessions`, which rustc names `*.o`; none
/// when it kept no sessions.
fn work_products(sessions: &Path) -> std::io::Result<u32> {
    let mut count = 0u32;
    let mut pending = vec![sessions.to_owned()];
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() && entry.path().extension().is_some_and(|e| e == "o") {
                count += 1;
            }
        }
    }
    Ok(count)
}

/// writes the workspace's `Cargo.lock`, which planning reads with `--locked`, before any timer.
async fn lock(toolchain: &Toolchain, root: &Path) -> Result<(), String> {
    let output = tokio::process::Command::new(&toolchain.cargo)
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .output()
        .await
        .map_err(|e| format!("running {}: {e}", toolchain.cargo.display()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "cargo generate-lockfile: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

/// runs `shikumi build` on the workspace at `root` with its state under `state`, timing it, with
/// the machine's CPU time across it, when it writes its trace to `trace`.
async fn build(
    backend: &Backend,
    root: &Path,
    executor: Executor,
    state: &Path,
    trace: Option<&Path>,
) -> Result<Timed, String> {
    let mut command = tokio::process::Command::new(&backend.shikumi);
    let invocation = shikumi_rust::cli::Invocation {
        manifest_path: root.join("Cargo.toml"),
        selection: backend.selection,
        toolchain: backend.toolchain.clone(),
        executor,
        slots: backend.slots,
        socket: backend.socket.clone(),
        trace: trace.map(Path::to_owned),
    };
    command
        .arg("build")
        .args(invocation.args())
        .env("XDG_STATE_HOME", state);
    let started_at_unix_ms = unix_ms();
    let (user_before, system_before) = machine_cpu().map_err(|e| e.to_string())?;
    let start_ns = monotonic_ns();
    let output = command
        .output()
        .await
        .map_err(|e| format!("running {}: {e}", backend.shikumi.display()))?;
    let wall_time_ns = monotonic_ns() - start_ns;
    let (user_after, system_after) = machine_cpu().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "shikumi build of {} failed: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(Timed {
        started_at_unix_ms,
        start_ns,
        wall_time_ns,
        user_ns: user_after.saturating_sub(user_before),
        system_ns: system_after.saturating_sub(system_before),
    })
}

/// the command's trace placed on the timer's clock, and the units an executor ran. the trace
/// starts inside the command, after the timer, and says when only to the millisecond, so its
/// spans are placed that much later, never past the build's end: what the command did before its
/// trace started is uncovered time, never time moved outside the timer.
fn rebuild(
    lines: &[Line],
    timed: &Timed,
    executor: Executor,
) -> Result<(Trace, Vec<String>), String> {
    let Some(Line::Header(header)) = lines.first() else {
        return Err("the trace has no header".to_owned());
    };
    let last_end = lines
        .iter()
        .filter_map(|line| match line {
            Line::Span(span) => Some(span.end_ns()),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let late = header
        .started_at_unix_ms
        .saturating_sub(timed.started_at_unix_ms)
        .saturating_mul(1_000_000)
        .min(timed.wall_time_ns.saturating_sub(last_end));
    let trace = Trace::starting_at(timed.start_ns);
    let mut ran = Vec::new();
    for line in &lines[1..] {
        match line {
            Line::Span(span) => trace.record(
                span.step(),
                None,
                timed.start_ns + late + span.start_ns(),
                timed.start_ns + late + span.end_ns(),
            ),
            Line::Unit(unit) => {
                if let UnitOutcome::Ran { run, .. } = unit.outcome {
                    let by = match run {
                        Run::Derivation => Executor::Derivation,
                        Run::OwnedSandbox { .. } => Executor::OwnedSandbox,
                    };
                    if by != executor {
                        return Err(format!(
                            "{} ran under {by:?}, not the {executor:?} asked for",
                            unit.unit
                        ));
                    }
                    ran.push(unit.unit.as_str().to_owned());
                }
            }
            Line::Header(_) => return Err("the trace has a second header".to_owned()),
        }
    }
    Ok((trace, ran))
}

/// how many of the workspace's crates had a unit run: a unit is named for its package, its
/// version and what it makes.
fn crates_built(crates: &[&str], ran: &[String]) -> u32 {
    let built: BTreeSet<&str> = crates
        .iter()
        .copied()
        .filter(|name| {
            let prefix = format!("{name}-0.1.0-");
            ran.iter().any(|unit| unit.starts_with(&prefix))
        })
        .collect();
    u32::try_from(built.len()).unwrap_or(u32::MAX)
}

/// every unit's action and output, as the build's own state database recorded them.
fn outputs(
    state: &Path,
) -> Result<Vec<(shikumi_derivation::StorePath, shikumi_derivation::StorePath)>, String> {
    let database =
        Database::open(&StateDir::in_state_home(state).database()).map_err(|e| e.to_string())?;
    let mut entries = database
        .read(|read| read.action_entries())
        .map_err(|e| e.to_string())?;
    entries.sort();
    Ok(entries)
}

/// one digest of a build's actions and the outputs they gave. outputs are content-addressed, so
/// two builds agree on it exactly when every unit gave the same bytes.
fn identity(entries: &[(shikumi_derivation::StorePath, shikumi_derivation::StorePath)]) -> Sha256 {
    let mut text = String::new();
    for (action, output) in entries {
        text.push_str(&action.to_string());
        text.push('\t');
        text.push_str(&output.to_string());
        text.push('\n');
    }
    Sha256::of(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(started_at_unix_ms: u64, run: &str) -> Vec<Line> {
        let text = format!(
            "{{\"kind\":\"header\",\"schema_version\":{{\"major\":3,\"minor\":0}},\"started_at_unix_ms\":{started_at_unix_ms}}}\n\
             {{\"kind\":\"span\",\"step\":\"connect\",\"unit\":null,\"start_ns\":0,\"end_ns\":100}}\n\
             {{\"kind\":\"span\",\"step\":\"compile\",\"unit\":\"c0001-0.1.0-codegen\",\"start_ns\":200,\"end_ns\":900}}\n\
             {{\"kind\":\"unit\",\"unit\":\"c0001-0.1.0-codegen\",\"outcome\":{{\"kind\":\"ran\",\"run\":{run},\"provenance\":\"asserted\"}}}}\n"
        );
        shikumi_trace::read(&text).unwrap()
    }

    const OWNED: &str = r#"{"executor":"owned-sandbox","fused":false,"seeded":false}"#;

    fn timed(started_at_unix_ms: u64, wall_time_ns: u64) -> Timed {
        Timed {
            started_at_unix_ms,
            start_ns: monotonic_ns(),
            wall_time_ns,
            user_ns: 0,
            system_ns: 0,
        }
    }

    // the trace starts inside the command, a few milliseconds after the timer: its spans move
    // later by that much, and never so far that one ends after the build did.
    #[test]
    fn a_trace_is_placed_after_the_timer_and_never_past_the_build() {
        let (trace, ran) = rebuild(
            &lines(1_000, OWNED),
            &timed(997, 3_000_000_000),
            Executor::OwnedSandbox,
        )
        .unwrap();
        assert_eq!(ran, ["c0001-0.1.0-codegen"]);
        let steps = steps::of(trace).unwrap();
        let connect = steps
            .buckets
            .iter()
            .find(|b| b.step == shikumi_trace::Step::Connect);
        assert_eq!(connect.unwrap().first_start_ns, 3_000_000);
        let (trace, _) = rebuild(
            &lines(1_000, OWNED),
            &timed(997, 1_000),
            Executor::OwnedSandbox,
        )
        .unwrap();
        let steps = steps::of(trace).unwrap();
        assert!(steps.buckets.iter().all(|b| b.last_end_ns <= 1_000));
    }

    #[test]
    fn a_unit_another_executor_ran_is_refused() {
        let error = rebuild(
            &lines(1_000, r#"{"executor":"derivation"}"#),
            &timed(1_000, 1_000_000),
            Executor::OwnedSandbox,
        )
        .err()
        .unwrap();
        assert!(error.contains("not the OwnedSandbox asked for"), "{error}");
    }

    // a crate counts once however many of its units ran, and a name that only starts like another
    // crate's isn't that crate.
    #[test]
    fn a_crate_is_built_once_whichever_of_its_units_ran() {
        let ran = [
            "c0001-0.1.0-metadata",
            "c0001-0.1.0-codegen",
            "c0001-0.1.0-test-lib",
            "c00010-0.1.0-codegen",
        ]
        .map(str::to_owned);
        assert_eq!(crates_built(&["c0001", "c0002", "c0010"], &ran), 1);
    }

    // what a row says of its units' warm state is what the build did: none when no output is in
    // the incremental family, and as many seeded units as the trace says, whatever a cold build
    // usually does.
    #[test]
    fn a_row_s_warm_state_is_what_its_build_recorded() {
        let family = |name: &str| Some(shikumi_contract::Family::new(name).unwrap());
        let ran = |name: &str, seeded: bool| {
            Line::Unit(shikumi_trace::UnitLine {
                unit: Text::new(name).unwrap(),
                outcome: UnitOutcome::Ran {
                    run: Run::OwnedSandbox {
                        fused: false,
                        seeded,
                    },
                    provenance: shikumi_trace::Provenance::Asserted,
                },
            })
        };
        let lines = [ran("a", true), ran("b", true), ran("c", false)];
        assert_eq!(
            warm_state(&lines, &[family("rust-dev"), None], 5),
            None,
            "no unit was incremental"
        );
        assert_eq!(
            warm_state(
                &lines,
                &[family("rust-dev"), family("rust-dev-incremental")],
                5
            ),
            Some(Warm {
                seeded: 2,
                work_products: 5,
                reused: 0
            })
        );
    }
}
