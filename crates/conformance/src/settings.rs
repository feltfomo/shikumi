//! what a daemon's sandbox setting makes of an output. the machine's script restarts its daemon
//! with another setting before each run of these. it gives each run what the restarted daemon reads
//! the setting as, so a setting that didn't take fails by name rather than as a wrong origin. the
//! runs share one state database, so a daemon that stops sandboxing between two builds is just
//! that.
//!
//! they run last on their machine, after its collection, and leave nothing another case reads.

use std::path::Path;
use std::sync::Arc;

use clap::ValueEnum;
use shikumi_action::{Action, Program, Template, Work, Writes};
use shikumi_derivation::{StoreName, StorePath};
use shikumi_engine::{Built, Choice, Confirmation, Engine, Plan, Unit};
use shikumi_push::{Audience, PushError};
use shikumi_state::{Database, Origin};
use shikumi_trace::Trace;
use shikumi_transport::StoreTransport;
use shikumi_transport::binary_cache::{Durability, FileCache};

use crate::HarnessError;
use crate::engine::{Context, Tools, engine, engine_error, opt0};
use crate::report::Report;

/// the paths the machine's script has the daemon add to its sandbox, each in a setting of its own,
/// under a directory every sandbox has: a file, which is mounted there, and a symlink, which is
/// copied.
const ADDED: &str = "/etc/shikumi-added";
const LINKED: &str = "/etc/shikumi-linked";

/// how the machine's daemon was set before the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Setting {
    Sandboxed,
    Unsandboxed,
    Relaxed,
    /// sandboxed, with [`ADDED`] among its sandbox paths.
    Added,
    /// sandboxed, with [`LINKED`] among them.
    Linked,
}

impl Setting {
    fn name(self) -> String {
        self.to_possible_value()
            .expect("no setting is skipped")
            .get_name()
            .to_owned()
    }

    /// what the daemon's own reading of the setting holds.
    fn read(self) -> &'static str {
        match self {
            Self::Sandboxed => "sandbox = true",
            Self::Unsandboxed => "sandbox = false",
            Self::Relaxed => "sandbox = relaxed",
            Self::Added => ADDED,
            Self::Linked => LINKED,
        }
    }

    /// what its reason holds where a build under it can't vouch for its output.
    fn reason(self) -> Option<&'static str> {
        match self {
            Self::Sandboxed | Self::Relaxed => None,
            Self::Unsandboxed => Some("it worked in"),
            Self::Added => Some(ADDED),
            Self::Linked => Some(LINKED),
        }
    }
}

/// two units, the second reading the first. with `outside` each asks its daemon for no sandbox,
/// which only a `relaxed` one gives.
#[derive(Debug)]
struct Seen {
    units: Vec<Unit>,
    outside: bool,
    system: String,
    tools: Tools,
}

impl Seen {
    fn new(context: &Context<'_>, name: &str, outside: bool) -> Arc<Self> {
        let unit = |part: &str, inputs| Unit {
            name: format!("seen-{part}-{name}-{}", context.salt.as_str()),
            inputs,
        };
        Arc::new(Self {
            units: vec![unit("first", vec![]), unit("second", vec![0])],
            outside,
            system: context.system.to_owned(),
            tools: context.tools.clone(),
        })
    }

    /// the actions of the plan's units, whose outputs `built` gave.
    fn actions<H>(&self, built: &Built<H>) -> Result<Vec<Action>, HarnessError> {
        (0..self.units.len())
            .map(|unit| {
                let inputs: Vec<StorePath> = self.units[unit]
                    .inputs
                    .iter()
                    .map(|&input| built.units[input].output.clone())
                    .collect();
                self.action(unit, &inputs).map_err(engine_error)
            })
            .collect()
    }
}

impl Plan for Seen {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        let dir = shikumi_derivation::StoreDir::default();
        let bb = format!("{}/bin/busybox", dir.display(&self.tools.busybox));
        let name = &self.units[unit].name;
        let read = inputs
            .first()
            .map(|input| format!("{bb} cat {}/out; ", dir.display(input)))
            .unwrap_or_default();
        let script = format!("{bb} mkdir $out; {{ {read}echo {name}; }} > $out/out");
        let mut action = Action::new(
            StoreName::new(name.clone()).map_err(|error| error.to_string())?,
            opt0(),
            Work::Compile,
            Writes::Directory,
            &self.system,
            Program {
                package: self.tools.busybox.clone(),
                path: "bin/busybox".to_owned(),
            },
            self.tools.witness.clone(),
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(script));
        if self.outside {
            action = action
                .env("__noChroot", "1")
                .map_err(|error| error.to_string())?;
        }
        Ok(inputs
            .iter()
            .fold(action, |action, input| action.input(input.clone())))
    }
}

async fn build<T: StoreTransport + Send + Sync + 'static>(
    engine: &Engine<T>,
    plan: &Arc<Seen>,
) -> Result<Built<T::Hold>, HarnessError> {
    let trace = Arc::new(Trace::start());
    engine
        .build(plan.clone(), &trace, shikumi_trace::Chain::start())
        .await
        .map_err(engine_error)
}

/// what vouches for each of `built`'s outputs, in plan order.
async fn origins<H>(work: &Path, built: &Built<H>) -> Result<String, HarnessError> {
    let outputs: Vec<StorePath> = built.units.iter().map(|unit| unit.output.clone()).collect();
    let database = Database::open(&work.join("state.sqlite"))?;
    let (outputs, origins) = database
        .read_blocking(move |read| {
            let origins = read.origins_of(&outputs)?;
            Ok((outputs, origins))
        })
        .await?;
    let said: Vec<String> = outputs
        .iter()
        .map(|output| format!("{:?}", origins.get(output)))
        .collect();
    Ok(said.join(", "))
}

fn both(origin: Origin) -> String {
    format!("{:?}, {:?}", Some(origin), Some(origin))
}

/// `holds` where one of `said` holds it, or everything said.
fn holding(holds: &str, said: &[String]) -> String {
    if said.iter().any(|one| one.contains(holds)) {
        holds.to_owned()
    } else {
        format!("{said:?}")
    }
}

pub(crate) async fn run<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    (setting, read): (Setting, &str),
    context: &Context<'_>,
    toolchain: &shikumi_rust::Toolchain,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let case = format!("daemon-{}", setting.name());
    report.push(
        &case,
        "what the restarted daemon reads its setting as",
        setting.read(),
        holding(setting.read(), &[read.trim().to_owned()]),
    );
    let work = context.work_dir.join("settings");
    let (engine, _) = engine(&store, &work, Choice::Derivations).await?;
    let plan = Seen::new(context, &setting.name(), false);
    let built = build(&engine, &plan).await?;
    let expected = match setting.reason() {
        None => Origin::Here,
        Some(_) => Origin::Asserted,
    };
    report.push(
        &case,
        "what vouches for a unit and one that reads it",
        both(expected),
        origins(&work, &built).await?,
    );
    let actions = plan.actions(&built)?;
    let trace = Arc::new(Trace::start());
    let (answer, _hold) = engine
        .confirm(
            &built.units[0].output,
            &actions[0],
            &[],
            &trace,
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    match setting.reason() {
        None => {
            report.push(
                &case,
                "a build with nothing to warn of",
                "[]",
                format!("{:?}", built.warnings),
            );
            report.push(
                &case,
                "confirming what's built here",
                format!("{:?}", Confirmation::AlreadyBuilt),
                format!("{answer:?}"),
            );
        }
        Some(reason) => {
            report.push(
                &case,
                "the reason the build gives",
                reason,
                holding(reason, &built.warnings),
            );
            let said = match answer {
                Confirmation::Unvouched { why } => why,
                other => format!("{other:?}"),
            };
            report.push(
                &case,
                "the reason a confirmation gives",
                reason,
                holding(reason, &[said]),
            );
        }
    }
    match setting {
        Setting::Sandboxed => lifted(&store, &plan, context, &case, report).await?,
        Setting::Unsandboxed => {
            // a daemon that doesn't sandbox starts a builder in a directory of its own choosing.
            let root = crate::rust::work_dir(context, "unsandboxed", toolchain).join("ws");
            let source = "pub fn a() -> u64 {\n    41\n}\n".to_owned();
            crate::rust::three_crates(&root, context, source, toolchain).await?;
            let engine = crate::rust::rust_engine(&store, &work, Choice::Derivations, None).await?;
            let plan = crate::rust::plan(context, toolchain, &root).await?;
            let said = match crate::rust::build(&engine, plan).await {
                Ok(_) => "built".to_owned(),
                Err(error) => error.to_string(),
            };
            report.push(&case, "a Rust workspace", "built", said);
        }
        Setting::Relaxed => {
            let plan = Seen::new(context, "outside", true);
            let built = build(&engine, &plan).await?;
            report.push(
                &case,
                "what vouches for units that asked for no sandbox",
                both(Origin::Asserted),
                origins(&work, &built).await?,
            );
        }
        Setting::Added | Setting::Linked => {}
    }
    Ok(())
}

/// from a fresh state database beside the store that already holds `plan`'s outputs, a push of them
/// is refused, and confirming what its refusal names, in its order, lets the same push through.
async fn lifted<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    plan: &Arc<Seen>,
    context: &Context<'_>,
    case: &str,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = context.work_dir.join("settings-fresh");
    let (engine, _) = engine(store, &work, Choice::Derivations).await?;
    let built = build(&engine, plan).await?;
    report.push(
        case,
        "from a fresh database, what vouches for outputs the store had",
        both(Origin::Asserted),
        origins(&work, &built).await?,
    );
    let database = Database::open(&work.join("state.sqlite"))?;
    let recording =
        shikumi_cache::Recording::new(store.clone(), database.clone(), shikumi_cache::Adder::Build);
    let cached =
        shikumi_cache::Cache::new(shikumi_cache::CacheDir::new(work.join("cache")), database);
    let exporting = shikumi_push::Exporting {
        cached: &cached,
        dir: context.dir,
    };
    let cache = FileCache::open(&work.join("pushed"), context.dir, Durability::Synced).await?;
    let pushing = std::slice::from_ref(&built.units[1].output);
    let push = || shikumi_push::push(&recording, exporting, &cache, Audience::Private, pushing, 4);
    let names = |paths: &[StorePath]| -> String {
        let names: Vec<&str> = paths.iter().map(StorePath::base_name).collect();
        names.join(", ")
    };
    let outputs: Vec<StorePath> = built.units.iter().map(|unit| unit.output.clone()).collect();
    let confirm = match push().await {
        Err(PushError::Refused { confirm, .. }) => confirm,
        Err(error) => return Err(error.into()),
        Ok(_) => Vec::new(),
    };
    report.push(
        case,
        "what a refused push says to confirm, in its order",
        names(&outputs),
        names(&confirm),
    );
    let actions = plan.actions(&built)?;
    let trace = Arc::new(Trace::start());
    let mut answers = Vec::new();
    for path in &confirm {
        let Some(unit) = outputs.iter().position(|output| output == path) else {
            continue;
        };
        let (answer, _hold) = engine
            .confirm(
                path,
                &actions[unit],
                &[],
                &trace,
                shikumi_trace::Chain::start(),
            )
            .await
            .map_err(engine_error)?;
        answers.push(answer);
    }
    report.push(
        case,
        "confirming each, whose bytes the store already held",
        format!("{:?}", [Confirmation::Confirmed, Confirmation::Confirmed]),
        format!("{answers:?}"),
    );
    let pushed = match push().await {
        Ok(pushed) => format!("uploaded, leaving out {}", pushed.skipped.len()),
        Err(error) => error.to_string(),
    };
    report.push(
        case,
        "the same push again",
        "uploaded, leaving out 0",
        pushed,
    );
    Ok(())
}
