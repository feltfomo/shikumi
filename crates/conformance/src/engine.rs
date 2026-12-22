//! the engine against a live daemon:
//!
//! - both executors run the same actions and have to give the same bytes;
//! - an input named in an action is read at its named path under both;
//! - a derivation's builder sees the cores the engine told it;
//! - confirmation turns an asserted output built only in its own family and only for the same
//!   bytes;
//! - a process the kernel won't let sandbox falls back to derivations that give the same bytes;
//! - Ctrl-C leaves no process and no temporary root behind.
//!
//! the owned sandbox binds its inputs from this machine's store, so its cases run on the socket and
//! the CLI, whose daemon is this machine's, and not over `ssh-ng`.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use shikumi_action::{Action, Family, OUTPUT, Piece, Program, Template, Work, Writes, output};
use shikumi_derivation::{NarNode, References, StoreDir, StoreName, StorePath};
use shikumi_engine::{Built, Choice, Config, Confirmation, Engine, Executor, Plan, Unit};
use shikumi_fixtures::rust_workspace::{Percent, RustWorkspace, RustWorkspaceParams};
use shikumi_state::Database;
use shikumi_trace::Trace;
use shikumi_transport::{BuildTarget, SourceNar, StoreTransport};

use crate::report::Report;
use crate::{HarnessError, Salt};

/// the tools the cases' actions run, as store paths the VM's store holds.
#[derive(Debug, Clone)]
pub(crate) struct Tools {
    /// a static busybox, at `bin/busybox`.
    pub(crate) busybox: StorePath,
    /// rustc, unwrapped, at `bin/rustc`.
    pub(crate) rustc: StorePath,
}

/// one unit of a plan the cases build.
#[derive(Debug, Clone)]
enum Kind {
    /// busybox `sh -c` with this script, where `{input}` is the first input's output and
    /// `{named}` the path the action names it at, which makes it a named input.
    Shell(String),
    /// rustc compiling the crate whose source is this store path, at opt-level 0.
    Rustc { krate: String, source: StorePath },
}

#[derive(Debug)]
struct Cases {
    units: Vec<Unit>,
    kinds: Vec<Kind>,
    family: Family,
    system: String,
    tools: Tools,
}

impl Plan for Cases {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        self.make(unit, inputs, self.family.clone())
            .map_err(|error| error.to_string())
    }
}

impl Cases {
    fn make(
        &self,
        unit: usize,
        inputs: &[StorePath],
        family: Family,
    ) -> Result<Action, HarnessError> {
        let dir = StoreDir::default();
        let name = StoreName::new(self.units[unit].name.clone())?;
        let action = match &self.kinds[unit] {
            Kind::Shell(script) => {
                // the owned sandbox makes a program's output as a directory, so a shell unit
                // writes its file as `out` inside, and its dependents read it there, under
                // either executor alike.
                let mut script = script.clone();
                let mut named = None;
                if let Some(input) = inputs.first() {
                    let shell_input = self.units[unit]
                        .inputs
                        .first()
                        .is_some_and(|&first| matches!(self.kinds[first], Kind::Shell(_)));
                    let within = if shell_input { "/out" } else { "" };
                    if script.contains("{named}") {
                        let at = shikumi_action::named_path(&dir, NAMED);
                        // the link a derivation makes names the input's directory, and what's read
                        // is the file in it.
                        script = script
                            .replace("{bb} cat {named}", &format!("{{bb}} cat {at}{within}"))
                            .replace("{named}", &at);
                        named = Some(input.clone());
                    }
                    let shown = dir.display(input);
                    script = script
                        .replace("{bb} cat {input}", &format!("{{bb}} cat {shown}{within}"))
                        .replace("{input}", &shown);
                }
                let bb = busybox(&dir, &self.tools);
                let script = format!(
                    "{bb} mkdir -p $out; out=$out/out; {}",
                    script.replace("{bb}", &bb)
                );
                let action = Action::new(
                    name,
                    family,
                    Work::Compile,
                    Writes::Directory,
                    &self.system,
                    program(&self.tools.busybox, "bin/busybox"),
                )
                .arg("sh")
                .arg("-c")
                .arg(Template::text(script));
                match named {
                    Some(input) => action.named(NAMED, input).map_err(engine_error)?,
                    None => action,
                }
            }
            Kind::Rustc { krate, source } => Action::new(
                name,
                family,
                Work::Compile,
                Writes::Directory,
                &self.system,
                program(&self.tools.rustc, "bin/rustc"),
            )
            .arg("--crate-name")
            .arg(krate.as_str())
            .arg("--edition=2024")
            .arg(Template::text(format!(
                "{}/src/lib.rs",
                dir.display(source)
            )))
            .arg("--crate-type=lib")
            .arg("-Copt-level=0")
            .arg(Template::text(format!("-Cmetadata={krate}")))
            // rustc writes the output's path into the rlib, and a content-addressed output can't
            // name its own path, so the path is remapped as Cargo's builds do theirs.
            .arg("--out-dir")
            .arg(Template::output())
            .arg(Template::new(vec![
                Piece::Text("--remap-path-prefix=".to_owned()),
                Piece::Output,
                Piece::Text("=/out".to_owned()),
            ]))
            .input(source.clone()),
        };
        Ok(inputs
            .iter()
            .fold(action, |action, input| action.input(input.clone())))
    }

    fn action_in(
        &self,
        unit: usize,
        inputs: &[StorePath],
        family: &str,
    ) -> Result<Action, HarnessError> {
        self.make(unit, inputs, Family::new(family).map_err(engine_error)?)
    }
}

fn program(package: &StorePath, path: &str) -> Program {
    Program {
        package: package.clone(),
        path: path.to_owned(),
    }
}

fn busybox(dir: &StoreDir, tools: &Tools) -> String {
    format!("{}/bin/busybox", dir.display(&tools.busybox))
}

pub(crate) fn engine_error(error: impl std::fmt::Display) -> HarnessError {
    HarnessError::Usage(format!("the engine: {error}"))
}

/// what a builder sees, written to its output. that's everything but `NIX_BUILD_CORES`,
/// `CARGO_MAKEFLAGS`, `out` and the supplementary groups, each left out for its own reason.
///
/// - both executors are told the same cores, but a derivation over `ssh-ng` isn't told any. its
///   daemon's own setting is checked on its own, by [`build_cores`].
/// - the owned sandbox alone names its jobserver in `CARGO_MAKEFLAGS`.
/// - `out`'s path in an output would make it refer to itself.
/// - an unprivileged sandbox can't drop its caller's groups (see `shikumi_action::builder`).
const ENVIRONMENT: &str = "{ {bb} env | {bb} grep -v -e '^NIX_BUILD_CORES=' -e '^CARGO_MAKEFLAGS=' -e '^out=' | {bb} sort; {bb} id -u; {bb} id -g; {bb} id -un; {bb} id -gn; {bb} pwd; {bb} hostname; \
     {bb} cat /etc/passwd /etc/group /etc/hosts; {bb} ls -a /build; } > $out";

/// the crate the opt-level 0 case compiles, from a small Rust workspace fixture. it's the first
/// crate, which depends on no other, added to the store as a content-addressed source.
pub(crate) async fn fixture_crate<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    salt: &Salt,
) -> Result<(String, StorePath), HarnessError> {
    let nz = |n| std::num::NonZeroU32::new(n).expect("every count given below is above zero");
    let workspace = RustWorkspace::generate(
        1,
        RustWorkspaceParams {
            crates: nz(3),
            depth: nz(2),
            dependencies_per_crate: nz(1),
            modules_per_crate: nz(2),
            functions_per_module: nz(4),
            generic_percent: Percent::new(25).map_err(engine_error)?,
            large_crate: None,
        },
    )
    .map_err(engine_error)?;
    let (krate, _) = workspace
        .crate_graph()
        .into_iter()
        .find(|(_, deps)| deps.is_empty())
        .ok_or_else(|| {
            HarnessError::Usage("the fixture has no crate without dependencies".to_owned())
        })?;
    let krate = krate.to_owned();
    let prefix = format!("crates/{krate}/");
    let rendered = workspace.render();
    let nar = NarNode::directory_of(rendered.files().filter_map(|(path, contents)| {
        Some((path.strip_prefix(&prefix)?, contents.as_bytes().to_vec()))
    }))
    .to_nar()?;
    let address = dir.source_address(
        &salt.name(&format!("{krate}-source"))?,
        nar.hash,
        References::default(),
    )?;
    store
        .add_sources(vec![SourceNar {
            address: address.clone(),
            nar_size: nar.bytes.len() as u64,
            nar: Box::new(std::io::Cursor::new(nar.bytes)),
        }])
        .await?;
    Ok((krate, address.path().clone()))
}

/// the units every executor builds alike: the overhead fixture's empty output, a chain reading it,
/// what a builder sees, and a fixture crate at opt-level 0.
fn identity(salt: &Salt, system: &str, tools: &Tools, krate: (String, StorePath)) -> Cases {
    let named = |name: &str| format!("{name}-{}", salt.as_str());
    let (krate, source) = krate;
    Cases {
        units: vec![
            Unit {
                name: named("empty"),
                inputs: vec![],
            },
            Unit {
                name: named("chain"),
                inputs: vec![0],
            },
            Unit {
                name: named("environment"),
                inputs: vec![],
            },
            Unit {
                name: named("crate"),
                inputs: vec![],
            },
        ],
        kinds: vec![
            Kind::Shell("{bb} touch $out".to_owned()),
            // the input at its named path. the owned sandbox binds it there. under a derivation
            // the program links it there, in the store directory a daemon's sandbox makes
            // writable to its builder's group, as the Rust builder links a library.
            Kind::Shell(
                "[ -e {named} ] || {bb} ln -s {input} {named}; {bb} cat {named} > $out; \
                 echo chain >> $out"
                    .to_owned(),
            ),
            Kind::Shell(ENVIRONMENT.to_owned()),
            Kind::Rustc { krate, source },
        ],
        family: opt0(),
        system: system.to_owned(),
        tools: tools.clone(),
    }
}

/// a unit and one reading it, named for `salt` and `tag`, so no earlier build in the store made
/// either. everything a build of them adds, the store lacked.
pub(crate) fn fresh(salt: &Salt, system: &str, tools: &Tools, tag: &str) -> impl Plan + use<> {
    let named = |name: &str| format!("{name}-{tag}-{}", salt.as_str());
    Cases {
        units: vec![
            Unit {
                name: named("first"),
                inputs: vec![],
            },
            Unit {
                name: named("second"),
                inputs: vec![0],
            },
        ],
        kinds: vec![
            Kind::Shell("echo first > $out".to_owned()),
            Kind::Shell("{bb} cat {input} > $out; echo second >> $out".to_owned()),
        ],
        family: opt0(),
        system: system.to_owned(),
        tools: tools.clone(),
    }
}

/// the fixture crate alone at opt-level 0, named for `salt` and `tag`, as rustc compiles it.
pub(crate) fn one_crate(
    salt: &Salt,
    system: &str,
    tools: &Tools,
    krate: (String, StorePath),
    tag: &str,
) -> impl Plan + use<> {
    let (krate, source) = krate;
    Cases {
        units: vec![Unit {
            name: format!("crate-{tag}-{}", salt.as_str()),
            inputs: vec![],
        }],
        kinds: vec![Kind::Rustc { krate, source }],
        family: opt0(),
        system: system.to_owned(),
        tools: tools.clone(),
    }
}

/// the name the chain case reads its input by.
const NAMED: &str = "first";

/// the family every case builds in, unless it's checking another.
pub(crate) fn opt0() -> Family {
    Family::new("opt0").expect("a family name")
}

pub(crate) async fn engine<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    work: &Path,
    choice: Choice,
) -> Result<(Engine<T>, Option<shikumi_engine::Fallback>), HarnessError> {
    let database =
        Database::open(&work.join("state.sqlite"))?.with_boot(shikumi_state::Boot::host());
    Engine::new(
        store.clone(),
        database,
        Config {
            dir: StoreDir::default(),
            work_dir: shikumi_engine::WorkPlace::on_disk(work.join("work")),
            slots: NonZeroUsize::new(4).expect("four isn't zero"),
            choice,
            cache: shikumi_engine::Cache {
                dir: shikumi_cache::CacheDir::new(work.join("cache")),
                handed: shikumi_engine::WorkPlace::on_disk(work.join("handed")),
                locks: shikumi_state::locks::Locks::at(&work.join("locks")),
            },
            // the VM's own Nix configuration, read as `shikumi build` reads it, so every
            // implementation's command and its output are exercised here.
            sessions: None,
            machine: None,
            cores: NonZeroUsize::new(4).expect("four isn't zero"),
        },
    )
    .await
    .map_err(engine_error)
}

/// what every case of a run shares.
#[derive(Debug)]
pub(crate) struct Context<'a> {
    pub(crate) dir: &'a StoreDir,
    pub(crate) system: &'a str,
    pub(crate) salt: &'a Salt,
    pub(crate) tools: &'a Tools,
    pub(crate) work_dir: &'a Path,
    /// the `cores` the daemon's own configuration sets, which a build it's told nothing sees.
    pub(crate) daemon_cores: Option<u32>,
}

/// every case, through `store`. the owned sandbox's need a store that's this machine's.
pub(crate) async fn run<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let Context {
        dir,
        system,
        salt,
        tools,
        work_dir,
        ..
    } = *context;
    let work = work_dir.join(format!("engine-{}", salt.as_str()));
    let krate = fixture_crate(store.as_ref(), dir, salt).await?;
    let plan = Arc::new(identity(salt, system, tools, krate));
    let (derivations, _) = engine(&store, &work.join("derivations"), Choice::Derivations).await?;
    let built = derivations
        .build(
            plan.clone(),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    for (unit, produced) in plan.units.iter().zip(&built.units) {
        report.note(
            "executor-identity",
            format!("{} through derivations", unit.name),
            dir.display(&produced.output),
        );
    }
    build_cores(&store, context, &work, report).await?;
    if !store.local() {
        return Ok(());
    }
    let (owned, fallback) = engine(&store, &work.join("owned"), Choice::Edit).await?;
    report.push(
        "sandbox-availability",
        "the owned sandbox, as an untrusted user",
        "available",
        fallback
            .as_ref()
            .map_or_else(|| "available".to_owned(), ToString::to_string),
    );
    if owned.executor() != Executor::OwnedSandbox {
        return Ok(());
    }
    let sandboxed = owned
        .build(
            plan.clone(),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    for ((unit, from_owned), from_derivation) in
        plan.units.iter().zip(&sandboxed.units).zip(&built.units)
    {
        if from_owned.output != from_derivation.output {
            // what differs is what a reader needs. the owned sandbox's is in its cache, the
            // derivation's in the store.
            let cache = shikumi_cache::CacheDir::new(work.join("owned").join("cache"));
            let at = |output: &StorePath| match sandboxed.cached.get(output) {
                Some(row) => shikumi_cache::name(&cache, row).map_or_else(
                    |error| format!("unnamed: {error}"),
                    |named| named.to_string_lossy().into_owned(),
                ),
                None => dir.display(output),
            };
            for (executor, output) in [
                ("owned sandbox", &from_owned.output),
                ("derivation", &from_derivation.output),
            ] {
                let shown = std::fs::read(format!("{}/out", at(output)))
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .unwrap_or_else(|error| format!("unreadable: {error}"));
                eprintln!(
                    "executor-identity: {}'s output from the {executor}:\n{shown}",
                    unit.name
                );
            }
        }
        report.push(
            "executor-identity",
            format!("{}'s output from both executors", unit.name),
            dir.display(&from_derivation.output),
            dir.display(&from_owned.output),
        );
    }
    confirmation(store.as_ref(), &owned, &plan, &sandboxed, context, report).await?;
    drop(sandboxed);
    fallback_child(&built, &plan, dir, salt, work_dir, report).await?;
    interrupt_child(Choice::Edit, salt, work_dir, report).await?;
    interrupt_child(Choice::Derivations, salt, work_dir, report).await?;
    Ok(())
}

/// the `NIX_BUILD_CORES` a derivation's builder sees. built by the engine, it's the cores the
/// engine told it, where the daemon builds on this machine, and the daemon's own `cores` over
/// `ssh-ng`, where it's told nothing. a build told nothing right after, on the same store, sees the
/// daemon's own again. a daemon that kept what the last build on it was told would show it here.
async fn build_cores<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    context: &Context<'_>,
    work: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    const CASE: &str = "build-cores";
    let Context {
        dir,
        system,
        salt,
        tools,
        daemon_cores,
        ..
    } = *context;
    let Some(daemon_cores) = daemon_cores else {
        return Ok(());
    };
    let cases = |name: &str| Cases {
        units: vec![Unit {
            name: format!("{name}-{}", salt.as_str()),
            inputs: vec![],
        }],
        kinds: vec![Kind::Shell("echo $NIX_BUILD_CORES > $out".to_owned())],
        family: opt0(),
        system: system.to_owned(),
        tools: tools.clone(),
    };
    let (engine, _) = engine(store, &work.join("cores"), Choice::Derivations).await?;
    let built = engine
        .build(
            Arc::new(cases("cores-told")),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    let (check, expected) = if store.local() {
        ("a derivation the engine built", engine.cores().get())
    } else {
        ("a derivation the engine built over ssh-ng", daemon_cores)
    };
    let seen = cores_seen(store.as_ref(), &built.units[0].output, &work.join("told")).await?;
    report.push(CASE, check, expected.to_string(), seen);
    drop(built);
    let action = cases("cores-untold").make(0, &[], opt0())?;
    let drv = action.derivation(dir).map_err(engine_error)?;
    store.add_derivations(&[&drv]).await?;
    let target = BuildTarget {
        derivation: drv.path().clone(),
        outputs: std::collections::BTreeSet::from([output().clone()]),
    };
    let untold = store
        .build(std::slice::from_ref(&target), None)
        .await?
        .pop()
        .and_then(|mut outputs| outputs.remove(OUTPUT))
        .ok_or_else(|| engine_error("the daemon reported no output for a build told nothing"))?;
    let seen = cores_seen(store.as_ref(), &untold, &work.join("untold")).await?;
    report.push(
        CASE,
        "a derivation told nothing, after one the engine built",
        daemon_cores.to_string(),
        seen,
    );
    Ok(())
}

/// the line a `cores` case's output holds, read through `store` and unpacked at `at`.
async fn cores_seen<T: StoreTransport>(
    store: &T,
    path: &StorePath,
    at: &Path,
) -> Result<String, HarnessError> {
    let info = store.query_path_info(std::slice::from_ref(path)).await?;
    let mut nar = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut store.read_nar(&info[0]), &mut nar)
        .await
        .map_err(engine_error)?;
    shikumi_derivation::restore(&mut std::io::Cursor::new(nar), at).map_err(engine_error)?;
    // a shell unit writes its file as `out` in its output, a directory.
    let read = std::fs::read_to_string(at.join("out")).map_err(engine_error)?;
    Ok(read.trim().to_owned())
}

/// confirmation of what the owned sandbox asserted. the same bytes in the same family confirm,
/// other bytes don't, and another family is refused.
async fn confirmation<T: StoreTransport + Send + Sync + 'static>(
    store: &T,
    owned: &Engine<T>,
    plan: &Cases,
    sandboxed: &Built<T::Hold>,
    context: &Context<'_>,
    report: &mut Report,
) -> Result<(), HarnessError> {
    const CASE: &str = "confirmation";
    let Context {
        dir,
        system,
        salt,
        tools,
        ..
    } = *context;
    let trace = Arc::new(Trace::start());
    // another family first, while the output is still asserted. once it's confirmed it's built,
    // and there's nothing left to refuse.
    let (answer, _hold) = owned
        .confirm(
            &sandboxed.units[0].output,
            &plan.action_in(0, &[], "opt0-other")?,
            &trace,
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    report.push(
        CASE,
        "an asserted output, rebuilt in another family",
        format!(
            "{:?}",
            Confirmation::OtherFamily {
                recorded: Some(opt0())
            }
        ),
        format!("{answer:?}"),
    );
    let empty = plan.action_in(0, &[], "opt0")?;
    let (answer, _hold) = owned
        .confirm(
            &sandboxed.units[0].output,
            &empty,
            &trace,
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    report.push(
        CASE,
        "an asserted output, rebuilt in its family with its bytes",
        format!("{:?}", Confirmation::Confirmed),
        format!("{answer:?}"),
    );
    // a unit whose bytes differ every run, asserted by the owned sandbox and then rebuilt.
    let random = Cases {
        units: vec![Unit {
            name: format!("random-{}", salt.as_str()),
            inputs: vec![],
        }],
        kinds: vec![Kind::Shell(
            "{bb} head -c 32 /dev/urandom > $out".to_owned(),
        )],
        family: opt0(),
        system: system.to_owned(),
        tools: tools.clone(),
    };
    let random = Arc::new(random);
    let asserted = owned
        .build(random.clone(), &trace, shikumi_trace::Chain::start())
        .await
        .map_err(engine_error)?;
    let (answer, _hold) = owned
        .confirm(
            &asserted.units[0].output,
            &random.action_in(0, &[], "opt0")?,
            &trace,
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    // what the record holds is what the sandbox gave, which the cache's row holds beside its copy.
    let recorded = asserted
        .cached
        .get(&asserted.units[0].output)
        .map(|row| row.nar_hash)
        .ok_or_else(|| engine_error("the owned sandbox's output isn't in the cache"))?;
    let _ = store;
    report.push(
        CASE,
        format!(
            "an asserted output {}, rebuilt with other bytes",
            dir.display(&asserted.units[0].output)
        ),
        format!("{:?}", Confirmation::Mismatch { recorded }),
        format!("{answer:?}"),
    );
    Ok(())
}

/// the flag a child run is started with, which the command line reads its [`Child`] from.
pub(crate) const CHILD: &str = "child";

/// a part of a run this harness starts as a process of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Child {
    /// the identity units through an engine that asked for the owned sandbox and can't have it.
    Fallback,
    /// a build through the owned sandbox that waits forever in a unit, until Ctrl-C.
    InterruptOwned,
    /// the same build as one derivation per unit.
    InterruptDerivations,
    /// the memory root's cases, in a namespace whose memory filesystem the run sizes.
    Memory,
}

impl Child {
    fn interrupting(choice: Choice) -> Self {
        match choice {
            Choice::Edit => Self::InterruptOwned,
            Choice::Derivations => Self::InterruptDerivations,
        }
    }

    fn name(self) -> String {
        self.to_possible_value()
            .expect("no child mode is skipped")
            .get_name()
            .to_owned()
    }

    /// the case its checks are reported under.
    fn case(self) -> String {
        match self {
            Self::Fallback => "sandbox-fallback".to_owned(),
            Self::InterruptOwned | Self::InterruptDerivations | Self::Memory => self.name(),
        }
    }
}

/// what a child says, one JSON line each, for the run that started it to read.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum Said {
    /// one check a child made, for the run that started it to report.
    Checked {
        case: String,
        check: String,
        expected: String,
        observed: String,
    },
    /// the executor its engine runs units with, and why it isn't the owned sandbox, if it isn't.
    Engine {
        executor: Executor,
        fallback: Option<String>,
    },
    /// a unit's output.
    Output {
        unit: String,
        path: String,
    },
    /// the output a build reused, whose temporary root the next build holds.
    Held {
        path: String,
    },
    Interrupted,
    /// the build ended without Ctrl-C, which it never should.
    Finished {
        detail: String,
    },
}

impl Said {
    pub(crate) fn say(&self) {
        println!(
            "{}",
            serde_json::to_string(self).expect("what a child says always serializes")
        );
    }

    /// a check, said.
    pub(crate) fn checked(
        case: &str,
        check: &str,
        expected: impl Into<String>,
        observed: impl Into<String>,
    ) {
        Self::Checked {
            case: case.to_owned(),
            check: check.to_owned(),
            expected: expected.into(),
            observed: observed.into(),
        }
        .say();
    }

    pub(crate) fn read(text: &str) -> Result<Vec<Self>, HarnessError> {
        text.lines()
            .map(|line| {
                serde_json::from_str(line)
                    .map_err(|error| engine_error(format!("a child said {line:?}: {error}")))
            })
            .collect()
    }
}

/// runs a child of this harness in a process that entered a user namespace and mapped nobody, so
/// the kernel refuses it the owned sandbox. it reports the fallback and the outputs it built.
async fn fallback_child<H>(
    built: &Built<H>,
    plan: &Cases,
    dir: &StoreDir,
    salt: &Salt,
    work_dir: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let case = Child::Fallback.case();
    let mut command = child_command(Child::Fallback, salt, work_dir)?;
    let unshare = || {
        // SAFETY: unshare takes a plain value and touches no memory.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    // SAFETY: the hook makes one system call, as a child may between the fork and the exec.
    unsafe { std::os::unix::process::CommandExt::pre_exec(&mut command, unshare) };
    let output = shikumi_parallel::process::output(command)
        .await
        .map_err(engine_error)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(engine_error(format!(
            "the fallback child failed: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let said = Said::read(&stdout)?;
    let (executor, fallback) = said
        .iter()
        .find_map(|said| match said {
            Said::Engine { executor, fallback } => Some((*executor, fallback.clone())),
            _ => None,
        })
        .ok_or_else(|| engine_error(format!("the fallback child named no executor: {stdout}")))?;
    eprintln!("{case}: {fallback:?}");
    report.push(
        &case,
        "a process the kernel refuses a user namespace",
        format!("{:?}, saying why", Executor::Derivation),
        match (executor, &fallback) {
            (Executor::Derivation, Some(_)) => format!("{executor:?}, saying why"),
            _ => format!("{executor:?}, saying {fallback:?}"),
        },
    );
    let outputs: BTreeMap<&str, &str> = said
        .iter()
        .filter_map(|said| match said {
            Said::Output { unit, path } => Some((unit.as_str(), path.as_str())),
            _ => None,
        })
        .collect();
    for (unit, produced) in plan.units.iter().zip(&built.units) {
        report.push(
            &case,
            format!("{}'s output through the fallback", unit.name),
            dir.display(&produced.output),
            outputs
                .get(unit.name.as_str())
                .copied()
                .unwrap_or("not built"),
        );
    }
    Ok(())
}

pub(crate) fn child_command(
    mode: Child,
    salt: &Salt,
    work_dir: &Path,
) -> Result<std::process::Command, HarnessError> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    args.extend([format!("--{CHILD}"), mode.name()]);
    let mut command = std::process::Command::new(std::env::current_exe().map_err(engine_error)?);
    command.args(args).env(
        "SHIKUMI_CONFORMANCE_CHILD_WORK",
        work_dir.join(format!("child-{}-{}", mode.name(), salt.as_str())),
    );
    Ok(command)
}

/// the work directory the run that started this child gave it.
pub(crate) fn child_work() -> Result<PathBuf, HarnessError> {
    std::env::var_os("SHIKUMI_CONFORMANCE_CHILD_WORK")
        .map(PathBuf::from)
        .ok_or_else(|| HarnessError::Usage("a child run needs its work directory".to_owned()))
}

/// the [`Child::Fallback`] child's run: the identity units through an engine that asked for the
/// owned sandbox, saying which executor it got and what it built.
pub(crate) async fn as_fallback_child<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
) -> Result<(), HarnessError> {
    let Context {
        dir,
        system,
        salt,
        tools,
        ..
    } = *context;
    let work = child_work()?;
    let (engine, fallback) = engine(&store, &work, Choice::Edit).await?;
    Said::Engine {
        executor: engine.executor(),
        fallback: fallback.map(|fallback| fallback.to_string()),
    }
    .say();
    let krate = fixture_crate(store.as_ref(), dir, salt).await?;
    let plan = Arc::new(identity(salt, system, tools, krate));
    let built = engine
        .build(
            plan.clone(),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    for (unit, produced) in plan.units.iter().zip(&built.units) {
        Said::Output {
            unit: unit.name.clone(),
            path: dir.display(&produced.output),
        }
        .say();
    }
    Ok(())
}

/// an interrupt child's run, its units run as `choice` says. it's a build that waits forever in a
/// unit, until Ctrl-C.
pub(crate) async fn as_interrupt_child<T: StoreTransport + Send + Sync + 'static>(
    choice: Choice,
    store: Arc<T>,
    context: &Context<'_>,
) -> Result<(), HarnessError> {
    let Context {
        dir,
        system,
        salt,
        tools,
        ..
    } = *context;
    let work = child_work()?;
    let mode = Child::interrupting(choice);
    let (engine, _) = engine(&store, &work, choice).await?;
    let marker = interrupt_marker(mode, salt);
    let quick = Unit {
        name: format!("quick-{}-{}", mode.name(), salt.as_str()),
        inputs: vec![],
    };
    let cases = |units: Vec<Unit>, kinds: Vec<Kind>| Cases {
        units,
        kinds,
        family: opt0(),
        system: system.to_owned(),
        tools: tools.clone(),
    };
    let first = engine
        .build(
            Arc::new(cases(
                vec![quick.clone()],
                vec![Kind::Shell("echo quick > $out".to_owned())],
            )),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    Said::Held {
        path: dir.display(&first.units[0].output),
    }
    .say();
    drop(first);
    let plan = Arc::new(cases(
        vec![
            quick,
            Unit {
                name: format!("slow-{}-{}", mode.name(), salt.as_str()),
                inputs: vec![0],
            },
        ],
        vec![
            Kind::Shell("echo quick > $out".to_owned()),
            Kind::Shell(format!("{{bb}} sleep 1000; : {marker}")),
        ],
    ));
    // the build roots nothing, so it has nothing to save, and one Ctrl-C ends it.
    let trace = Arc::new(Trace::start());
    match shikumi_engine::interruptible(|_| {
        engine.build(plan, &trace, shikumi_trace::Chain::start())
    })
    .await
    {
        Err(shikumi_engine::Interrupted) => Said::Interrupted.say(),
        Ok(result) => Said::Finished {
            detail: format!("{:?}", result.map(|built| built.units)),
        }
        .say(),
    }
    Ok(())
}

fn interrupt_marker(mode: Child, salt: &Salt) -> String {
    format!("shikumi-{}-{}", mode.name(), salt.as_str())
}

/// how long a unit gets to start, which under the daemon includes its sandbox's setup.
const START: Duration = Duration::from_secs(120);
/// how long a process or a temporary root gets to go once the build is stopped.
const STOP: Duration = Duration::from_secs(60);

/// Ctrl-C to a child running a build. its unit's processes have to stop, and the temporary root
/// its build held on a reused output has to go, both seen here from outside. an owned build's
/// reused output is Shikumi's cache's, which the store is never asked to hold.
async fn interrupt_child(
    choice: Choice,
    salt: &Salt,
    work_dir: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let mode = Child::interrupting(choice);
    let case = mode.case();
    let marker = interrupt_marker(mode, salt);
    let mut command = child_command(mode, salt, work_dir)?;
    command.stdout(std::process::Stdio::piped());
    let mut child =
        shikumi_parallel::process::spawn(command, shikumi_parallel::process::OnDrop::Kill)
            .await
            .map_err(engine_error)?;
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().expect("stdout is piped"));
    let mut line = String::new();
    tokio::io::AsyncBufReadExt::read_line(&mut stdout, &mut line)
        .await
        .map_err(engine_error)?;
    let held = match Said::read(&line)?.pop() {
        Some(Said::Held { path }) => path,
        other => return Err(engine_error(format!("the child held nothing: {other:?}"))),
    };
    let deadline = tokio::time::Instant::now() + START;
    let running = loop {
        let found = crate::probes::scan(&marker).await?;
        if !found.is_empty() || tokio::time::Instant::now() >= deadline {
            break found;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    report.push(
        &case,
        "the unit's process before Ctrl-C",
        "running",
        if running.is_empty() {
            "never seen"
        } else {
            "running"
        },
    );
    let held_while_running = match choice {
        Choice::Edit => Rooted::Not,
        Choice::Derivations => Rooted::Temporarily,
    };
    report.push(
        &case,
        "the reused output before Ctrl-C",
        held_while_running.to_string(),
        rooted(&held).await?.to_string(),
    );
    let pid = child
        .id()
        .ok_or_else(|| engine_error("the child ended early"))?;
    // SAFETY: kill sends a signal to a process this harness started and hasn't reaped.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) };
    let mut said = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut said)
        .await
        .map_err(engine_error)?;
    let status = child.wait().await.map_err(engine_error)?;
    report.push(
        &case,
        "the child after Ctrl-C",
        format!("{:?}", Said::Interrupted),
        match (Said::read(&said)?.pop(), status.success()) {
            (Some(Said::Interrupted), true) => format!("{:?}", Said::Interrupted),
            (last, _) => format!("{status}: {last:?}"),
        },
    );
    let deadline = tokio::time::Instant::now() + STOP;
    let (gone, unrooted) = loop {
        let gone = crate::probes::scan(&marker).await?.is_empty();
        let unrooted = rooted(&held).await? == Rooted::Not;
        if (gone && unrooted) || tokio::time::Instant::now() >= deadline {
            break (gone, unrooted);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    report.push(
        &case,
        "the unit's process after Ctrl-C",
        "stopped",
        if gone { "stopped" } else { "still running" },
    );
    report.push(
        &case,
        "the reused output after Ctrl-C",
        Rooted::Not.to_string(),
        if unrooted {
            Rooted::Not.to_string()
        } else {
            Rooted::Temporarily.to_string()
        },
    );
    Ok(())
}

/// whether the daemon keeps a path as a root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rooted {
    Temporarily,
    Not,
}

impl fmt::Display for Rooted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Temporarily => "a temporary root",
            Self::Not => "not a root",
        })
    }
}

/// whether the daemon lists `path` as a root, as an untrusted user sees the list. a temporary
/// root's name is censored, but the path it keeps is there.
async fn rooted(path: &str) -> Result<Rooted, HarnessError> {
    let mut roots = std::process::Command::new("nix-store");
    roots.args(["--gc", "--print-roots"]);
    let output = shikumi_parallel::process::output(roots)
        .await
        .map_err(|source| {
            HarnessError::Usage(format!("can't run nix-store --gc --print-roots: {source}"))
        })?;
    let listed = String::from_utf8_lossy(&output.stdout);
    Ok(
        if !path.is_empty()
            && listed
                .lines()
                .any(|line| line.ends_with(&format!(" -> {path}")))
        {
            Rooted::Temporarily
        } else {
            Rooted::Not
        },
    )
}
