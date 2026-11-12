//! the Rust backend measured through the product: `shikumi build` timed from outside as the Cargo
//! baseline times `cargo`. it's the one path from a real build to a record: [`row`] times a
//! [`Job`] in a [`Session`] and makes its record, which both `shikumi-bench backend` and the bar
//! take their rows from, with [`Lineage`] following which outputs a seeded run made and
//! [`Reference`] what they're held to.
//!
//! what a record says comes from what the command left: its trace for the buckets, which units
//! ran and the bytes sent, and its state database for each unit's output. `shikumi-bench backend`
//! gives each build a workspace new to the store and a state directory of its own, so every unit
//! runs and no action index from another build stands in for one, and an untimed build of the same
//! workspace by the other executor, with its own state, is the reference.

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
    Candidate, Cpu, CpuTime, Fixture, Identity, Machine, Mechanism, NixEnvironment,
    NixImplementation, Outcome, Record, RecordParts, RunIdentity, Scenario, Transport, Warm,
};
use crate::steps;

/// how `shikumi build` is run and what its records say of where it ran.
#[derive(Debug, Clone)]
pub struct Shikumi {
    pub selection: Selection,
    /// the `shikumi` command, which finds its toolchain as it would for a user.
    pub shikumi: PathBuf,
    /// the toolchain directory, whose cargo writes each workspace's lock before the timer starts.
    pub toolchain: PathBuf,
    pub slots: NonZeroUsize,
    pub socket: PathBuf,
    pub machine: Machine,
    pub environment: NixEnvironment,
    pub run: RunIdentity,
}

/// what a backend measurement runs.
#[derive(Debug, Clone)]
pub struct Backend {
    /// the first iteration's seed; each later one adds its number.
    pub seed: u64,
    pub params: RustWorkspaceParams,
    pub executor: Executor,
    pub iterations: u32,
    pub work_dir: PathBuf,
    pub shikumi: Shikumi,
}

/// one `shikumi build` as it was timed.
pub(crate) struct Timed {
    started_at_unix_ms: u64,
    start_ns: u64,
    wall_time_ns: u64,
    machine: CpuTime,
}

/// the store and the Nix every record of a measurement names, opened once for it.
pub(crate) struct Session {
    store: WorkerStore,
    nix: NixImplementation,
    toolchain: Toolchain,
}

impl Session {
    pub(crate) async fn open(shikumi: &Shikumi, work_dir: &Path) -> Result<Self, String> {
        let dir = StoreDir::default();
        let toolchain =
            Toolchain::from_links(&shikumi.toolchain, &dir).map_err(|e| e.to_string())?;
        let cli = CliStore::connect(dir.clone(), work_dir)
            .await
            .map_err(|e| format!("finding the Nix on the PATH: {e}"))?;
        let store = WorkerStore::connect(
            Endpoint::Socket(shikumi.socket.clone()),
            dir,
            NonZeroUsize::MIN,
        )
        .await
        .map_err(|e| format!("connecting to {}: {e}", shikumi.socket.display()))?;
        let trust = store.trust().await.map_err(|e| e.to_string())?;
        let nix = crate::nix::implementation(
            cli.implementation(),
            shikumi.environment,
            crate::nix::settings()?,
            trust,
        )?;
        Ok(Self {
            store,
            nix,
            toolchain,
        })
    }

    pub(crate) async fn close(self) -> Result<(), String> {
        self.store.close().await.map_err(|e| e.to_string())
    }

    /// writes `root`'s `Cargo.lock`, which planning reads with `--locked`, before any timer.
    pub(crate) async fn lock(&self, root: &Path) -> Result<(), String> {
        lock(&self.toolchain, root).await
    }
}

/// where a build's outputs are held to when none of its units was seeded.
pub(crate) enum Reference<'a> {
    /// the digest an earlier reference build of the same state gave.
    Known(Sha256),
    /// a build by the other executor, untimed, of the workspace at `root`, as it stands, from an
    /// empty start: with its state under `state`, which holds no action index yet.
    Build { root: &'a Path, state: &'a Path },
}

/// one timed `shikumi build` and what its record names.
pub(crate) struct Job<'a> {
    pub(crate) root: &'a Path,
    pub(crate) state: &'a Path,
    pub(crate) trace: &'a Path,
    pub(crate) executor: Executor,
    pub(crate) scenario: Scenario,
    pub(crate) fixture: &'a Fixture,
    pub(crate) crates: &'a [&'a str],
    pub(crate) iteration: u32,
}

/// which units' outputs, in one worktree's builds so far, a run that started from an earlier
/// session made, by unit name. a unit that ran says so for itself; one an index found keeps what
/// its output was.
#[derive(Debug, Default)]
pub(crate) struct Lineage(std::collections::HashMap<String, bool>);

impl Lineage {
    /// takes in a build's unit lines and says how many of the units it names end with an output
    /// a seeded run made.
    fn after(&mut self, lines: &[Line]) -> u32 {
        let mut seeded = 0;
        for line in lines {
            let Line::Unit(unit) = line else { continue };
            let name = unit.unit.as_str();
            let made_seeded = match unit.outcome {
                UnitOutcome::Ran {
                    run: Run::OwnedSandbox { seeded, .. },
                    ..
                } => Some(seeded),
                UnitOutcome::Ran { .. } | UnitOutcome::Failed { .. } => Some(false),
                UnitOutcome::Reused => None,
            };
            // a unit an index found keeps what its output was, so only a run changes the entry.
            let made_seeded = match (made_seeded, self.0.get_mut(name)) {
                (Some(made), Some(known)) => {
                    *known = made;
                    made
                }
                (Some(made), None) => {
                    self.0.insert(name.to_owned(), made);
                    made
                }
                (None, known) => known.is_some_and(|known| *known),
            };
            seeded += u32::from(made_seeded);
        }
        seeded
    }
}

/// a timed job's record, and the reference digest it was compared with, if it was.
pub(crate) struct Row {
    pub(crate) record: Record,
    pub(crate) reference: Option<Sha256>,
}

/// times `job`'s build and makes its record from what the build left behind. its outputs are
/// held to `reference` unless a seeded run made one of them.
pub(crate) async fn row(
    shikumi: &Shikumi,
    session: &Session,
    job: &Job<'_>,
    lineage: &mut Lineage,
    reference: Reference<'_>,
) -> Result<Row, String> {
    let timed = build(shikumi, job.root, job.executor, job.state, Some(job.trace)).await?;
    // counted before any reference build, which may keep sessions of its own.
    let work_products = tokio::task::spawn_blocking({
        let sessions = shikumi_rust::sessions_dir(job.root);
        move || work_products(&sessions)
    })
    .await
    .expect("counting files doesn't panic")
    .map_err(|e| format!("counting the build's work products: {e}"))?;
    let text = tokio::fs::read_to_string(job.trace)
        .await
        .map_err(|e| format!("reading {}: {e}", job.trace.display()))?;
    let lines = shikumi_trace::read(&text).map_err(|e| e.to_string())?;
    let (trace, ran) = rebuild(&lines, &timed, job.executor)?;
    let steps = steps::of(trace).map_err(|e| e.to_string())?;
    let built = crates_built(job.crates, &ran);
    let sent = build_line(&lines).ok_or("the build's trace doesn't say what it sent")?;
    let (entries, families) = tokio::task::spawn_blocking({
        let state = job.state.to_owned();
        move || {
            let entries = outputs(&state)?;
            let families = families(&state, &entries)?;
            Ok::<_, String>((entries, families))
        }
    })
    .await
    .expect("reading a state database doesn't panic")?;
    let seeded_outputs = lineage.after(&lines);
    let warm = warm_state(&lines, &families, work_products, seeded_outputs)?;
    let seeded = warm.is_some_and(|warm| warm.seeded_outputs > 0);
    let (identity, reference) = if seeded {
        (Identity::Seeded, None)
    } else {
        let reference = match reference {
            Reference::Known(digest) => digest,
            Reference::Build { root, state } => {
                let other = match job.executor {
                    Executor::OwnedSandbox => Executor::Derivation,
                    Executor::Derivation => Executor::OwnedSandbox,
                };
                build(shikumi, root, other, state, None).await?;
                let state = state.to_owned();
                tokio::task::spawn_blocking(move || outputs(&state))
                    .await
                    .expect("reading a state database doesn't panic")
                    .map(|entries| identity(&entries))?
            }
        };
        (
            Identity::Compared {
                outputs: identity(&entries),
                reference,
            },
            Some(reference),
        )
    };
    let model = job.fixture.model().map_err(|e| e.to_string())?;
    let units = model.graph.units;
    let expected = job
        .scenario
        .expected_built(&model)
        .ok_or("a backend job is a Rust build")?;
    let mechanism = match job.executor {
        Executor::OwnedSandbox => Mechanism::OwnedSandbox,
        Executor::Derivation => Mechanism::DerivationPerUnit,
    };
    let record = Record::new(RecordParts {
        started_at_unix_ms: timed.started_at_unix_ms,
        machine: shikumi.machine.clone(),
        nix: Some(session.nix.clone()),
        candidate: Candidate {
            name: Identifier::new("shikumi").expect("a literal identifier"),
            // the command and the harness are one workspace's, at the record's commit.
            version: Text::new(env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?,
            mechanism,
        },
        run: shikumi.run.clone(),
        transport: Some(Transport::DaemonSocket),
        fixture: job.fixture.clone(),
        scenario: job.scenario,
        selection: Some(shikumi.selection),
        incremental: Some(warm.is_some()),
        iteration: job.iteration,
        slots: Some(
            NonZeroU32::new(u32::try_from(shikumi.slots.get()).unwrap_or(u32::MAX))
                .expect("a slot count above zero fits"),
        ),
        wall_time_ns: timed.wall_time_ns,
        cpu: Cpu::Machine {
            machine: timed.machine,
        },
        buckets: steps.buckets,
        covered_ns: steps.covered_ns,
        outcome: Outcome::Build {
            built,
            skipped: units - built,
            expected_built: expected,
            source_bytes_sent: sent.source_bytes_sent,
            output_bytes_sent: sent.output_bytes_sent,
            identity,
            warm,
        },
        store_valid_paths: None,
    })
    .map_err(|e| e.to_string())?;
    Ok(Row { record, reference })
}

/// one cold record per iteration, each of a workspace new to the store, held to a build of the
/// same workspace by the other executor with its own state.
pub async fn measure(
    backend: &Backend,
    write: &mut dyn FnMut(&Record) -> Result<(), String>,
) -> Result<(), String> {
    let session = Session::open(&backend.shikumi, &backend.work_dir).await?;
    for iteration in 0..backend.iterations {
        let seed = backend.seed + u64::from(iteration);
        let workspace =
            RustWorkspace::generate(seed, backend.params.clone()).map_err(|e| e.to_string())?;
        let rendered = workspace.render();
        let run_dir = backend.work_dir.join(format!("seed-{seed}"));
        let root = run_dir.join("ws");
        let fixture = Fixture::RustWorkspace {
            seed,
            parameters: backend.params.clone(),
            digest: rendered.digest(),
        };
        tokio::task::spawn_blocking({
            let root = root.clone();
            move || rendered.write_new(&root)
        })
        .await
        .expect("writing a workspace doesn't panic")
        .map_err(|e| format!("writing the workspace to {}: {e}", root.display()))?;
        session.lock(&root).await?;
        let root = tokio::fs::canonicalize(&root)
            .await
            .map_err(|e| e.to_string())?;
        let crates: Vec<&str> = workspace
            .crate_graph()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let reference_state = run_dir.join("reference-state");
        let job = Job {
            root: &root,
            state: &run_dir.join("state"),
            trace: &run_dir.join("trace.jsonl"),
            executor: backend.executor,
            scenario: Scenario::Cold,
            fixture: &fixture,
            crates: &crates,
            iteration,
        };
        let row = row(
            &backend.shikumi,
            &session,
            &job,
            &mut Lineage::default(),
            Reference::Build {
                root: &root,
                state: &reference_state,
            },
        )
        .await?;
        write(&row.record)?;
    }
    session.close().await
}

/// what a build's units started from, as the build recorded it. a build is incremental when any
/// output is in the incremental family, which only a unit with a session builds in. an
/// incremental build whose trace has no build line saying what it reused is an error, not a row
/// that reused nothing.
fn warm_state(
    lines: &[Line],
    families: &[Option<shikumi_contract::Family>],
    work_products: u32,
    seeded_outputs: u32,
) -> Result<Option<Warm>, String> {
    let incremental = shikumi_rust::RustFamily::DevIncremental.as_str();
    if !families
        .iter()
        .flatten()
        .any(|family| family.as_str() == incremental)
    {
        return Ok(None);
    }
    let reused = build_line(lines)
        .and_then(|build| build.reused)
        .ok_or("an incremental build's trace doesn't say what its sessions reused")?;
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
    Ok(Some(Warm {
        seeded: u32::try_from(seeded).unwrap_or(u32::MAX),
        seeded_outputs,
        work_products,
        reused: u32::try_from(reused).unwrap_or(u32::MAX),
    }))
}

/// what the trace says the whole build sent and reused.
fn build_line(lines: &[Line]) -> Option<shikumi_trace::BuildLine> {
    lines.iter().find_map(|line| match line {
        Line::Build(build) => Some(*build),
        _ => None,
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
    backend: &Shikumi,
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
    let machine = machine_cpu().map_err(|e| e.to_string())?;
    let start_ns = monotonic_ns();
    let output = command
        .output()
        .await
        .map_err(|e| format!("running {}: {e}", backend.shikumi.display()))?;
    let wall_time_ns = monotonic_ns() - start_ns;
    let machine = machine_cpu().map_err(|e| e.to_string())?.since(machine);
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
        machine,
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
            Line::Build(_) => {}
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
            "{{\"kind\":\"header\",\"schema_version\":{{\"major\":3,\"minor\":1}},\
             \"started_at_unix_ms\":{started_at_unix_ms}}}\n\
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
            machine: CpuTime::default(),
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
    // the incremental family, as many seeded units as the trace says, whatever a cold build
    // usually does, and the work products its sessions line says were reused.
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
        let incremental = [family("rust-dev"), family("rust-dev-incremental")];
        let lines = [ran("a", true), ran("b", true), ran("c", false)];
        assert_eq!(
            warm_state(&lines, &[family("rust-dev"), None], 5, 2),
            Ok(None),
            "no unit was incremental"
        );
        let error = warm_state(&lines, &incremental, 5, 2).unwrap_err();
        assert!(
            error.contains("doesn't say what its sessions reused"),
            "{error}"
        );
        let mut lines = lines.to_vec();
        lines.push(Line::Build(shikumi_trace::BuildLine {
            source_bytes_sent: 1,
            output_bytes_sent: 1,
            reused: Some(4),
        }));
        assert_eq!(
            warm_state(&lines, &incremental, 5, 2),
            Ok(Some(Warm {
                seeded: 2,
                seeded_outputs: 2,
                work_products: 5,
                reused: 4
            }))
        );
    }

    // an output keeps the lineage of the run that made it: a seeded run's output counts in every
    // later build that finds it in the index, until a run from an empty start replaces it.
    #[test]
    fn a_kept_output_keeps_whether_a_seeded_run_made_it() {
        let unit = |name: &str, outcome: UnitOutcome| {
            Line::Unit(shikumi_trace::UnitLine {
                unit: Text::new(name).unwrap(),
                outcome,
            })
        };
        let ran = |seeded| UnitOutcome::Ran {
            run: Run::OwnedSandbox {
                fused: false,
                seeded,
            },
            provenance: shikumi_trace::Provenance::Asserted,
        };
        let mut lineage = Lineage::default();
        assert_eq!(
            lineage.after(&[unit("a", ran(false)), unit("b", ran(false))]),
            0
        );
        assert_eq!(
            lineage.after(&[unit("a", ran(true)), unit("b", UnitOutcome::Reused)]),
            1
        );
        assert_eq!(
            lineage.after(&[
                unit("a", UnitOutcome::Reused),
                unit("b", UnitOutcome::Reused)
            ]),
            1,
            "a build that ran nothing keeps the seeded output"
        );
        assert_eq!(
            lineage.after(&[unit("a", ran(false)), unit("b", UnitOutcome::Reused)]),
            0
        );
    }
}
