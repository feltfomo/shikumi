//! the Rust backend's units under both executors. like the engine's other cases, the owned sandbox
//! needs this machine's store, so this runs on the socket and the CLI.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::StorePath;
use shikumi_engine::{Choice, Config, Engine, Plan};
use shikumi_fixtures::rust_workspace::{Percent, RustWorkspace, RustWorkspaceParams};
use shikumi_rust::{RustPlan, Selection, Toolchain};
use shikumi_state::Database;
use shikumi_trace::{Seed, Trace};
use shikumi_transport::StoreTransport;

use crate::HarnessError;
use crate::engine::{Context, engine_error};
use crate::report::Report;

/// a work directory of `case`'s own for `toolchain`, so each toolchain's run of a case starts
/// empty.
pub(crate) fn work_dir(context: &Context<'_>, case: &str, toolchain: &Toolchain) -> PathBuf {
    context.work_dir.join(format!(
        "{case}-{}-{}",
        context.salt.as_str(),
        toolchain.rustc.store_name().as_str()
    ))
}

pub(crate) fn io(path: &Path) -> impl FnOnce(std::io::Error) -> HarnessError + '_ {
    move |error| HarnessError::Usage(format!("{}: {error}", path.display()))
}

/// writes each of `files`, a path under `root` and its contents, making its directories, on the
/// blocking pool, as a case lays out its workspace.
pub(crate) async fn write_files(
    root: &Path,
    files: Vec<(&'static str, String)>,
) -> Result<(), HarnessError> {
    let root = root.to_owned();
    shikumi_parallel::blocking(move || {
        for (path, contents) in files {
            let target = root.join(path);
            let parent = target.parent().expect("a file is in a directory");
            std::fs::create_dir_all(parent).map_err(io(parent))?;
            std::fs::write(&target, contents).map_err(io(&target))?;
        }
        Ok::<_, HarnessError>(())
    })
    .await
}

/// adds `text` to the end of the file at `path`, on the blocking pool, as a case's edit does.
#[track_caller]
pub(crate) fn append(
    path: &Path,
    text: String,
) -> impl Future<Output = Result<(), HarnessError>> + Send + 'static {
    let path = path.to_owned();
    shikumi_parallel::blocking(move || {
        let before = std::fs::read_to_string(&path).map_err(io(&path))?;
        std::fs::write(&path, format!("{before}{text}")).map_err(io(&path))
    })
}

/// writes the workspace, with the run's salt in each crate so every run builds afresh, and its
/// lock.
pub(crate) async fn workspace(
    root: &Path,
    salt: &str,
    toolchain: &Toolchain,
) -> Result<(), HarnessError> {
    let nz = |n| NonZeroU32::new(n).expect("every count given below is above zero");
    let workspace = RustWorkspace::generate(
        1,
        RustWorkspaceParams {
            crates: nz(4),
            depth: nz(3),
            dependencies_per_crate: nz(1),
            modules_per_crate: nz(2),
            functions_per_module: nz(4),
            generic_percent: Percent::new(25).map_err(engine_error)?,
            large_crate: None,
        },
    )
    .map_err(engine_error)?;
    let rendered = workspace.render();
    let (written, salt) = (root.to_owned(), salt.to_owned());
    shikumi_parallel::blocking(move || {
        for (path, contents) in rendered.files() {
            let target = written.join(path);
            let parent = target.parent().expect("a file is in a directory");
            std::fs::create_dir_all(parent).map_err(io(parent))?;
            std::fs::write(&target, contents).map_err(io(&target))?;
            if path.ends_with("/Cargo.toml") {
                let salted = parent.join("salt");
                std::fs::write(&salted, &salt).map_err(io(&salted))?;
            }
        }
        Ok::<_, HarnessError>(())
    })
    .await?;
    // one crate has a build script that generates code into OUT_DIR and sets a variable for rustc,
    // which the crate reads, so its session records reads that only the build script's output
    // gives.
    let scripted = root.join("crates").join(first_crate(root)?);
    let script = scripted.join("build.rs");
    shikumi_parallel::blocking(move || std::fs::write(&script, BUILD_SCRIPT).map_err(io(&script)))
        .await?;
    append(&scripted.join("src/lib.rs"), format!("\n{FROM_SCRIPT}")).await?;
    // the same crate loads a proc macro, and both its build script and the macro list the
    // package's directory into their outputs, in the order the directory gives. `listed.txt`
    // beside `listed/` is a pair a NAR orders the other way from the files' paths as bytes, so
    // both executors have to show the source in one order for every unit to give the same bytes.
    //
    // its package also links to a directory at the workspace's root, as jj v0.47.1's cli/docs
    // does. its build script picks the path to include by whether the link reaches the file. the
    // include goes through the link only when the source holds what the link points at.
    let (listed, lister, notes) = (
        scripted.clone(),
        root.join("macros/lister"),
        root.join("notes"),
    );
    shikumi_parallel::blocking(move || {
        for (path, contents) in [
            (
                listed.join("listed.txt"),
                "beside a directory of its own name\n",
            ),
            (listed.join("listed/inside.txt"), "inside it\n"),
            (lister.join("Cargo.toml"), LISTER_MANIFEST),
            (lister.join("src/lib.rs"), LISTER),
            (notes.join("guide.md"), "reached through a link\n"),
        ] {
            let parent = path.parent().expect("a file is in a directory");
            std::fs::create_dir_all(parent).map_err(io(parent))?;
            std::fs::write(&path, contents).map_err(io(&path))?;
        }
        let link = listed.join("notes");
        std::os::unix::fs::symlink("../../notes", &link).map_err(io(&link))?;
        Ok::<_, HarnessError>(())
    })
    .await?;
    append(
        &scripted.join("Cargo.toml"),
        "\n[dependencies.lister]\npath = \"../../macros/lister\"\n".to_owned(),
    )
    .await?;
    append(&scripted.join("src/lib.rs"), format!("\n{LISTED}")).await?;
    let runtime = scripted.join("tests/runtime.rs");
    // the same crate has a binary and a test that runs it, which the edit below rebuilds, so the
    // test's seeded compile reads a binary at a new store path.
    let shouting = scripted.clone();
    shikumi_parallel::blocking(move || {
        for (path, contents) in [
            (runtime, AT_RUN_TIME),
            (shouting.join("src/bin/shout.rs"), SHOUT),
            (shouting.join("tests/shout.rs"), SHOUTS),
            (shouting.join("shout.txt"), "first\n"),
        ] {
            let parent = path.parent().expect("a file is in a directory");
            std::fs::create_dir_all(parent).map_err(io(parent))?;
            std::fs::write(&path, contents).map_err(io(&path))?;
        }
        Ok::<_, HarnessError>(())
    })
    .await?;
    lock(toolchain, root).await
}

/// writes, and locks, a workspace of three crates at `root`: a library `a` of `a_source`, with the
/// run's salt beside it, a library `b` on `a`, and an executable `app` on both.
pub(crate) async fn three_crates(
    root: &Path,
    context: &Context<'_>,
    a_source: String,
    toolchain: &Toolchain,
) -> Result<(), HarnessError> {
    write_files(
        root,
        vec![
            (
                "Cargo.toml",
                "[workspace]\nresolver = \"3\"\nmembers = [\"a\", \"b\", \"app\"]\n".to_owned(),
            ),
            (
                "a/Cargo.toml",
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n".to_owned(),
            ),
            ("a/src/lib.rs", a_source),
            ("a/salt", context.salt.as_str().to_owned()),
            (
                "b/Cargo.toml",
                "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\na = { path = \"../a\" }\n"
                    .to_owned(),
            ),
            ("b/src/lib.rs", "pub fn b() -> u64 {\n    a::a() + 1\n}\n".to_owned()),
            (
                "app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\na = { path = \"../a\" }\nb = { path = \"../b\" }\n"
                    .to_owned(),
            ),
            (
                "app/src/main.rs",
                "fn main() {\n    println!(\"{}\", a::a() + b::b());\n}\n".to_owned(),
            ),
        ],
    )
    .await?;
    lock(toolchain, root).await
}

/// builds `plan` with `engine`, under a trace of its own.
pub(crate) async fn build<T: StoreTransport + Send + Sync + 'static>(
    engine: &shikumi_engine::Engine<T>,
    plan: Arc<RustPlan>,
) -> Result<shikumi_engine::Built<T::Hold>, HarnessError> {
    engine
        .build(
            plan,
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)
}

/// builds `plan`, the workspace at `root`'s, as `shikumi build` does, rooted in its generations
/// with no owner to leave work to. so what its outputs name, such as the source a test reads as it
/// runs, is in the store when it returns.
async fn build_rooted<T: StoreTransport + Send + Sync + 'static>(
    engine: &shikumi_engine::Engine<T>,
    plan: Arc<RustPlan>,
    root: &Path,
    trace: &Arc<Trace>,
) -> Result<shikumi_engine::Built<T::Hold>, HarnessError> {
    let rooting = shikumi_engine::Rooting {
        generations: shikumi_outputs::Generations::for_worktree(root, std::num::NonZeroUsize::MIN),
        cached: false,
        interrupt: None,
        owner: false,
        registered: shikumi_engine::Registered::done(),
    };
    engine
        .build_rooted(plan, trace, shikumi_trace::Chain::start(), &rooting)
        .await
        .map_err(engine_error)
}

/// the first line of a failed build's error that names a compiler error, or `failed`.
pub(crate) fn first_error(error: &str) -> String {
    error
        .lines()
        .find(|line| line.contains("error["))
        .unwrap_or("failed")
        .to_owned()
}

/// writes the lock of the workspace at `root`, which Cargo writes offline since nothing in it
/// comes from a registry, and a plan made `--locked` needs.
pub(crate) async fn lock(toolchain: &Toolchain, root: &Path) -> Result<(), HarnessError> {
    let mut locking = std::process::Command::new(&toolchain.cargo);
    locking
        .args(["generate-lockfile", "--offline"])
        .current_dir(root);
    let status = shikumi_parallel::process::status(locking)
        .await
        .map_err(io(&toolchain.cargo))?;
    if !status.success() {
        return Err(HarnessError::Usage(format!(
            "cargo generate-lockfile in {} ended with {status}",
            root.display()
        )));
    }
    Ok(())
}

pub(crate) async fn plan(
    context: &Context<'_>,
    toolchain: &Toolchain,
    root: &Path,
) -> Result<Arc<RustPlan>, HarnessError> {
    let plan = shikumi_rust::plan(
        context.dir,
        toolchain,
        &root.join("Cargo.toml"),
        Selection::Tests,
        Choice::Edit,
        &shikumi_rust::Caller::current()
            .map_err(engine_error)?
            .at(root),
        (&Trace::start(), &shikumi_rust::Machine::here().boot),
    )
    .await
    .map_err(engine_error)?;
    Ok(Arc::new(plan))
}

/// the sessions of the worktree at `root` for an engine [`rust_engine`] makes in `work`, in the
/// cache it gives that engine.
pub(crate) fn sessions_of(work: &Path, root: &Path) -> shikumi_engine::Sessions {
    shikumi_engine::Sessions::of(
        &shikumi_cache::CacheDir::new(work.join("cache")),
        shikumi_outputs::Generations::for_worktree(root, std::num::NonZeroUsize::MIN).dir(),
    )
}

pub(crate) async fn rust_engine<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    work: &Path,
    choice: Choice,
    sessions: Option<shikumi_engine::Sessions>,
) -> Result<Engine<T>, HarnessError> {
    let database =
        Database::open(&work.join("state.sqlite"))?.with_boot(shikumi_state::Boot::host());
    let (engine, _) = Engine::new(
        store.clone(),
        database,
        Config {
            dir: shikumi_derivation::StoreDir::default(),
            work_dir: shikumi_engine::WorkPlace::on_disk(work.join("work")),
            slots: std::num::NonZeroUsize::new(4).expect("four isn't zero"),
            choice,
            cache: shikumi_engine::Cache {
                dir: shikumi_cache::CacheDir::new(work.join("cache")),
                handed: shikumi_engine::WorkPlace::on_disk(work.join("handed")),
                locks: shikumi_state::locks::Locks::at(&work.join("locks")),
                fetching: shikumi_engine::Fetching::on_disk(work.join("fetches")),
            },
            sessions,
            machine: None,
            cores: std::num::NonZeroUsize::new(4).expect("four isn't zero"),
        },
    )
    .await
    .map_err(engine_error)?;
    Ok(engine)
}

/// puts the `.crate` files `crates`, each beside the store path Shikumi's download of it has, where
/// [`rust_engine`]'s owned builds under `work` find what they've downloaded, since the machine
/// can't download them.
pub(crate) async fn bring(
    work: &Path,
    crates: Vec<(StorePath, PathBuf)>,
) -> Result<(), HarnessError> {
    let work = work.to_owned();
    shikumi_parallel::blocking(move || {
        let cache = shikumi_cache::Cache::new(
            shikumi_cache::CacheDir::new(work.join("cache")),
            Database::open(&work.join("state.sqlite"))?,
        );
        shikumi_cache::Downloads::on_disk(work.join("fetches"))
            .bring(&cache, &crates)
            .map_err(engine_error)
    })
    .await
}

/// where each of `built`'s outputs is, in plan order. that's its stable name in the cache for an
/// output an owned build made, whose engine worked under `work`, and the store otherwise.
pub(crate) fn located<H>(
    built: &shikumi_engine::Built<H>,
    work: &Path,
    context: &Context<'_>,
) -> Result<Vec<PathBuf>, HarnessError> {
    let cache = shikumi_cache::CacheDir::new(work.join("cache"));
    built
        .units
        .iter()
        .map(|unit| match built.cached.get(&unit.output) {
            Some(row) => shikumi_cache::name(&cache, row).map_err(io(cache.root())),
            None => Ok(PathBuf::from(context.dir.display(&unit.output))),
        })
        .collect()
}

/// what each unit that reads nodes is given beside its direct libraries, both ways it's worked
/// out. one is the named inputs the owned sandbox shows its program, from the nodes the plan
/// made. the other is the libraries the builder gives rustc, from the nodes' files in the store.
/// the two agree, and some compile reaches a library only through a node, two levels down.
fn given(
    plan: &RustPlan,
    outputs: &[StorePath],
    context: &Context<'_>,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let mut nodes: HashMap<StorePath, shikumi_engine::Node> = HashMap::new();
    for (unit, made) in plan.units().iter().enumerate() {
        let inputs: Vec<StorePath> = made.inputs.iter().map(|&i| outputs[i].clone()).collect();
        if let Some(node) = plan.node(unit, &inputs).map_err(engine_error)? {
            nodes.insert(outputs[unit].clone(), node);
        }
    }
    let (mut reading, mut differing) = (0, Vec::new());
    for made in plan.units() {
        let read: Vec<&StorePath> = made
            .inputs
            .iter()
            .map(|&input| &outputs[input])
            .filter(|path| nodes.contains_key(*path))
            .collect();
        if read.is_empty() {
            continue;
        }
        reading += 1;
        let (mut shown, mut linked) = (BTreeSet::new(), BTreeSet::new());
        let (mut waiting, mut seen) = (read.clone(), HashSet::new());
        while let Some(path) = waiting.pop() {
            if !seen.insert(path) {
                continue;
            }
            let node = &nodes[path];
            shown.extend(
                node.named
                    .iter()
                    .map(|(name, _)| shikumi_action::named_path(context.dir, name)),
            );
            waiting.extend(&node.nodes);
            let file = context.dir.display(path);
            let text = std::fs::read_to_string(&file).map_err(io(Path::new(&file)))?;
            let written = shikumi_rust_builder::Node::parse(&text).map_err(HarnessError::Usage)?;
            linked.extend(written.libraries.into_iter().map(|(named, _)| named));
        }
        if shown != linked {
            differing.push(made.name.clone());
        }
    }
    report.push(
        "rust-nodes",
        "units whose nodes' named inputs differ from the libraries the builder reads from them",
        "none",
        if differing.is_empty() {
            "none".to_owned()
        } else {
            differing.join(", ")
        },
    );
    report.push(
        "rust-nodes",
        "units that read a library two levels down through a node",
        "more than none",
        if reading > 0 {
            "more than none"
        } else {
            "none"
        }
        .to_owned(),
    );
    Ok(())
}

/// the plan with every node naming none of its libraries. a compile that needs a library below
/// its direct ones then can't find it, so a derivation build of it fails, naming the crate.
struct Withheld(Arc<RustPlan>);

impl Plan for Withheld {
    fn units(&self) -> &[shikumi_engine::Unit] {
        self.0.units()
    }

    fn inputs(&self) -> &[shikumi_engine::Input] {
        self.0.inputs()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<shikumi_action::Action, String> {
        self.0.action(unit, inputs)
    }

    fn node(
        &self,
        unit: usize,
        inputs: &[StorePath],
    ) -> Result<Option<shikumi_engine::Node>, String> {
        let Some(mut node) = self.0.node(unit, inputs)? else {
            return Ok(None);
        };
        let mut written = shikumi_rust_builder::Node::parse(&node.text)?;
        written.libraries.clear();
        node.text = written.render()?;
        node.named.clear();
        Ok(Some(node))
    }
}

/// the withheld control. a derivation build of the plan with its nodes naming no library fails,
/// and says which crate it couldn't find.
async fn withheld<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    work: &Path,
    plan: &Arc<RustPlan>,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let engine = rust_engine(store, &work.join("withheld"), Choice::Derivations, None).await?;
    // a library's crate is named by its metadata unit, a proc macro's by its one compile.
    let crates: Vec<String> = plan
        .units()
        .iter()
        .filter_map(|unit| {
            unit.name
                .strip_suffix("-metadata")
                .or_else(|| unit.name.strip_suffix("-proc-macro"))
        })
        .filter_map(|name| {
            name.rsplit_once('-')
                .map(|(name, _)| name.replace('-', "_"))
        })
        .collect();
    let built = engine
        .build(
            Arc::new(Withheld(plan.clone())),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await;
    let seen = match built {
        Ok(_) => "built".to_owned(),
        Err(error) => {
            let error = error.to_string();
            match crates
                .iter()
                .find(|name| error.contains(&format!("can't find crate for `{name}`")))
            {
                Some(name) => format!("refused, naming {name}"),
                None => format!("refused without naming a withheld crate: {error}"),
            }
        }
    };
    report.push(
        "rust-nodes",
        "a derivation build whose nodes withhold every library below a compile's direct ones",
        "refused, naming a crate",
        if seen.starts_with("refused, naming ") {
            "refused, naming a crate".to_owned()
        } else {
            seen
        },
    );
    Ok(())
}

/// runs every test harness `engine` built of the plan, from its package's directory as Cargo
/// runs it, once the binaries it starts are valid in the store, and reports its exit. `located`
/// is where each output is.
async fn run_tests<T: StoreTransport + Send + Sync + 'static, H>(
    (engine, built): (&shikumi_engine::Engine<T>, &shikumi_engine::Built<H>),
    plan: &RustPlan,
    located: &[PathBuf],
    case: &str,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let outputs: Vec<StorePath> = built.units.iter().map(|unit| unit.output.clone()).collect();
    for executable in plan.executables().filter(|executable| executable.test) {
        let hold = T::Hold::default();
        shikumi_engine::ready_to_run(engine, plan, executable.unit, &outputs, &hold)
            .await
            .map_err(engine_error)?;
        let program = located[executable.unit].join(executable.file);
        run_harness(
            executable.target,
            &program,
            executable.directory,
            case,
            report,
        )
        .await?;
    }
    Ok(())
}

/// runs the test harness `program` of `target` from `directory` and reports how it exited, and,
/// when it failed, what it printed, so the report says why.
async fn run_harness(
    target: &str,
    program: &Path,
    directory: &Path,
    case: &str,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let mut test = std::process::Command::new(program);
    test.current_dir(directory)
        .stdin(std::process::Stdio::null());
    let ran = shikumi_parallel::process::output(test)
        .await
        .map_err(io(program))?;
    report.push(
        case,
        format!("{target}'s test harness runs"),
        "exit status: 0",
        ran.status.to_string(),
    );
    if !ran.status.success() {
        report.note(
            case,
            format!("{target}'s test harness printed"),
            format!(
                "stdout: {}\nstderr: {}",
                String::from_utf8_lossy(&ran.stdout),
                String::from_utf8_lossy(&ran.stderr)
            ),
        );
    }
    Ok(())
}

/// plans a small generated workspace as `shikumi build --tests` plans one, and builds it as one
/// derivation per unit and in the owned sandbox. both have to give the same bytes for every unit
/// from an empty start, canonical rlibs, lld's links and incremental sessions included, and each
/// test harness, linked against those rlibs, has to run.
pub(crate) async fn run<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    toolchain: &Toolchain,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = work_dir(context, "rust", toolchain);
    let root = work.join("ws");
    workspace(&root, context.salt.as_str(), toolchain).await?;
    let plan = plan(context, toolchain, &root).await?;
    let derivations =
        rust_engine(&store, &work.join("derivations"), Choice::Derivations, None).await?;
    let built = derivations
        .build(
            plan.clone(),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    let sessions = sessions_of(&work.join("owned"), &root);
    let kept = sessions.dir.clone();
    let owned = rust_engine(&store, &work.join("owned"), Choice::Edit, Some(sessions)).await?;
    let sandboxed = owned
        .build(
            plan.clone(),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    for (unit, (from_derivation, from_owned)) in plan
        .units()
        .iter()
        .zip(built.units.iter().zip(&sandboxed.units))
    {
        report.push(
            "rust-executor-identity",
            format!(
                "{}'s output from both executors, each from an empty start",
                unit.name
            ),
            context.dir.display(&from_derivation.output),
            context.dir.display(&from_owned.output),
        );
    }
    let outputs: Vec<_> = built.units.iter().map(|unit| unit.output.clone()).collect();
    run_tests(
        (&derivations, &built),
        &plan,
        &located(&built, &work, context)?,
        "rust-linked-runs",
        report,
    )
    .await?;
    given(&plan, &outputs, context, report)?;
    withheld(&store, &work, &plan, report).await?;
    let slots = std::fs::read_dir(&kept).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| entry.path().join("session").is_dir())
            .count()
    });
    report.push(
        "rust-seeding",
        "sessions the owned build kept from its empty start",
        "more than none",
        if slots == 0 {
            "none".to_owned()
        } else {
            "more than none".to_owned()
        },
    );
    // an edit to every crate, so each one's compile is seeded from the session the last build
    // kept. the generated crates' functions are plain arithmetic, and a function added to
    // each changes its code.
    for path in plan_sources(&root)? {
        let text = std::fs::read_to_string(&path).map_err(io(&path))?;
        std::fs::write(
            &path,
            format!("{text}\npub fn seeded_edit() -> u64 {{ 7 }}\n"),
        )
        .map_err(io(&path))?;
    }
    // a module the edit adds, which the compile has to find in its source.
    let scripted = root.join("crates").join(first_crate(&root)?);
    let lib = scripted.join("src/lib.rs");
    let text = std::fs::read_to_string(&lib).map_err(io(&lib))?;
    std::fs::write(&lib, format!("{text}\npub mod added;\n")).map_err(io(&lib))?;
    let added = scripted.join("src/added.rs");
    std::fs::write(&added, "pub fn added() -> u64 { 8 }\n").map_err(io(&added))?;
    // the binary's output changes, so it's rebuilt at a new store path, and its test, compiled
    // again from its seeded session, has to run that binary and see the change.
    let shout = scripted.join("shout.txt");
    // naming the toolchain, since a source the other's run already added isn't added again.
    let second = format!("second, by {}\n", toolchain.rustc.store_name().as_str());
    std::fs::write(&shout, second).map_err(io(&shout))?;
    drop(plan);
    let edited = self::plan(context, toolchain, &root).await?;
    let trace = Arc::new(Trace::start());
    let seeded = build_rooted(&owned, edited.clone(), &root, &trace).await?;
    // the edit reaches the crate whose build script and proc macro list its source. they read a
    // copy of it, so nothing goes to the store for them. the source goes there once the compilers
    // are done, since that crate's runtime test names it.
    report.push(
        "rust-listed-sources",
        "when the edit's owned build added a source to the store",
        AFTER_COMPILES,
        added_when(&trace.finish().map_err(engine_error)?.spans),
    );
    for (executor, warnings) in [
        ("derivations'", &built.warnings),
        ("owned", &sandboxed.warnings),
    ] {
        report.push(
            "rust-listed-sources",
            format!("sources the first {executor} build showed as found"),
            "none",
            warnings
                .iter()
                .find(|warning| warning.contains("read a source in the order its disk lists it"))
                .map_or("none", String::as_str),
        );
    }
    // every unit the edit made run its own process and that keeps a session, a codegen unit, a
    // build script's compile or a test harness, starts from the session the first build kept in
    // the cache, the build script's crate included. a pair's metadata unit is released by its
    // codegen unit's process and runs nothing itself, and a build script's run keeps no session.
    let metadata: std::collections::BTreeSet<usize> =
        edited.pairs().iter().map(|pair| pair.metadata).collect();
    // the owned build's outputs are its cache's, read at their stable names.
    let cache = shikumi_cache::CacheDir::new(work.join("owned").join("cache"));
    let named: HashMap<StorePath, PathBuf> = seeded
        .cached
        .iter()
        .map(|(path, row)| {
            shikumi_cache::name(&cache, row)
                .map(|named| (path.clone(), named))
                .map_err(io(cache.root()))
        })
        .collect::<Result<_, _>>()?;
    let mut keeping = 0;
    for (unit, produced) in seeded.units.iter().enumerate() {
        if metadata.contains(&unit)
            || !matches!(produced.outcome, shikumi_trace::Outcome::Ran { .. })
        {
            continue;
        }
        let inputs: Vec<_> = edited.units()[unit]
            .inputs
            .iter()
            .map(|&input| seeded.units[input].output.clone())
            .collect();
        let action = edited.action(unit, &inputs).map_err(engine_error)?;
        if edited
            .warm(unit, &inputs, &action, &Default::default(), &|path| {
                named
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| PathBuf::from(context.dir.display(path)))
            })
            .is_some()
        {
            keeping += 1;
        }
    }
    report.push(
        "rust-seeding",
        "units the edit's owned build ran that started from the worktree's own session",
        keeping.to_string(),
        seeded.seeds.of(Seed::Own).to_string(),
    );
    report.push(
        "rust-seeding",
        "work products the seeded build's sessions kept from their seeds",
        "more than none",
        if seeded.reused > 0 {
            "more than none".to_owned()
        } else {
            "none".to_owned()
        },
    );
    for (build, warnings) in [("first", &sandboxed.warnings), ("edited", &seeded.warnings)] {
        report.warned(
            "rust-seeding",
            format!("warm-state warnings from the {build} owned build"),
            warnings,
            |_| false,
        );
    }
    run_tests(
        (&owned, &seeded),
        &edited,
        &located(&seeded, &work.join("owned"), context)?,
        "rust-seeded-runs",
        report,
    )
    .await?;
    drop(edited);
    // a file no compile and no build script reads, beside the scripted crate's sources. it's in
    // the package's source, so every action of the package changes, and each unit is found
    // again by what it read. the one exception is the harness whose binary names its source,
    // which runs again for any change to it, and has to find the new file at run time.
    let notes = scripted.join("NOTES.md");
    std::fs::write(&notes, "unread\n").map_err(io(&notes))?;
    let unread = self::plan(context, toolchain, &root).await?;
    let again = build_rooted(&owned, unread.clone(), &root, &Arc::new(Trace::start())).await?;
    report.push(
        "rust-reads",
        "units an edit to a file nothing reads ran, besides the harness naming its source",
        "none",
        ran(&unread, &again, |name| !name.ends_with("-test-runtime")),
    );
    run_tests(
        (&owned, &again),
        &unread,
        &located(&again, &work.join("owned"), context)?,
        "rust-reads-runs",
        report,
    )
    .await?;
    drop(unread);
    // the scripted crate's source edited again. its compiles run, and its build script, which
    // declares it reads only `build.rs`, doesn't.
    let text = std::fs::read_to_string(&lib).map_err(io(&lib))?;
    std::fs::write(
        &lib,
        format!("{text}\npub fn declared_edit() -> u64 {{ 9 }}\n"),
    )
    .map_err(io(&lib))?;
    let declared = self::plan(context, toolchain, &root).await?;
    let rerun = owned
        .build(
            declared.clone(),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    report.push(
        "rust-reads",
        "build script runs an edit to a source the script doesn't declare ran",
        "none",
        ran(&declared, &rerun, |name| name.ends_with("-build-run")),
    );
    report.push(
        "rust-reads",
        "units the edit to the scripted crate's source ran",
        "more than none",
        if ran(&declared, &rerun, |_| true) == "none" {
            "none".to_owned()
        } else {
            "more than none".to_owned()
        },
    );
    lints(context, toolchain, &store, &work, report).await
}

/// a workspace whose `[workspace.lints]` denies a lint its member breaks, which Cargo refuses. the
/// owned build refuses it too, naming the lint. once the lint only warns, the build succeeds
/// and what the compiler warned is in what the build hands back to show.
async fn lints<T: StoreTransport + Send + Sync + 'static>(
    context: &Context<'_>,
    toolchain: &Toolchain,
    store: &Arc<T>,
    work: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let root = work.join("lints");
    let member = root.join("a");
    shikumi_parallel::blocking({
        let member = member.clone();
        move || std::fs::create_dir_all(member.join("src")).map_err(io(&member))
    })
    .await?;
    let manifest = |level: &str| {
        format!(
            "[workspace]\nresolver = \"3\"\nmembers = [\"a\"]\n\n\
             [workspace.lints.rust]\ndead_code = \"{level}\"\n"
        )
    };
    let files = [
        (
            member.join("Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [lints]\nworkspace = true\n"
                .to_owned(),
        ),
        // salted, so every run compiles it afresh.
        (
            member.join("src/lib.rs"),
            format!(
                "pub const SALT: &str = \"{}\";\n\nfn never_called() {{}}\n",
                context.salt.as_str()
            ),
        ),
        (root.join("Cargo.toml"), manifest("deny")),
    ];
    shikumi_parallel::blocking(move || {
        files
            .into_iter()
            .try_for_each(|(path, text)| std::fs::write(&path, text).map_err(io(&path)))
    })
    .await?;
    lock(toolchain, &root).await?;
    let owned = rust_engine(store, &work.join("lints-owned"), Choice::Edit, None).await?;
    let denied = owned
        .build(
            plan(context, toolchain, &root).await?,
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await;
    report.push(
        "rust-lints",
        "a build of a crate that breaks a lint its workspace denies",
        "refused, naming dead_code",
        match denied {
            Ok(_) => "built".to_owned(),
            Err(error) if names_the_lint(&error.to_string()) => {
                "refused, naming dead_code".to_owned()
            }
            Err(error) => format!("refused without naming the lint: {error}"),
        },
    );
    let derivations = rust_engine(
        store,
        &work.join("lints-derivations"),
        Choice::Derivations,
        None,
    )
    .await?;
    let refused = match build(&derivations, plan(context, toolchain, &root).await?).await {
        Ok(_) => "built".to_owned(),
        Err(error) => error.to_string(),
    };
    report.push(
        "rust-lints",
        "a build of derivations that breaks the lint names it, and quotes no line of Shikumi's own",
        "yes",
        if names_the_lint(&refused) && !shikumi_witness::is_in(&refused) {
            "yes".to_owned()
        } else {
            refused
        },
    );
    let path = root.join("Cargo.toml");
    let warn = manifest("warn");
    shikumi_parallel::blocking(move || std::fs::write(&path, warn).map_err(io(&path))).await?;
    for (engine, built_as, check) in [
        (
            &owned,
            "owned",
            "what the build hands back to show once the lint only warns",
        ),
        (
            &derivations,
            "derivation",
            "what a build of derivations hands back to show once the lint only warns",
        ),
    ] {
        // salted by the executor too, so neither takes the other's output.
        let path = member.join("src/lib.rs");
        let text = format!(
            "pub const SALT: &str = \"{} {built_as}\";\n\nfn never_called() {{}}\n",
            context.salt.as_str()
        );
        shikumi_parallel::blocking(move || std::fs::write(&path, text).map_err(io(&path))).await?;
        let warned = engine
            .build(
                plan(context, toolchain, &root).await?,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .map_err(engine_error)?;
        report.push(
            "rust-lints",
            check,
            "the compiler's warning naming dead_code",
            if warned
                .printed
                .iter()
                .any(|(_, printed)| names_the_lint(printed))
            {
                "the compiler's warning naming dead_code".to_owned()
            } else {
                "no warning naming dead_code".to_owned()
            },
        );
    }
    Ok(())
}

/// what [`added_when`] says of a build that added a source only once its compilers were done.
const AFTER_COMPILES: &str = "after its last compile";

/// when a build whose trace has `spans` first added a source to the store, beside its compiles.
fn added_when(spans: &[shikumi_trace::Span]) -> &'static str {
    use shikumi_trace::Step;
    let compiles = || {
        spans
            .iter()
            .filter(|span| matches!(span.step(), Step::Compile | Step::Link))
    };
    let added = spans
        .iter()
        .filter(|span| span.step() == Step::SourceAdd)
        .map(|span| span.start_ns())
        .min();
    match (
        added,
        compiles().map(|span| span.start_ns()).min(),
        compiles().map(|span| span.end_ns()).max(),
    ) {
        (None, ..) => "never",
        (_, None, _) | (_, _, None) => "in a build that compiled nothing",
        (Some(added), Some(first), _) if added < first => "before its first compile",
        (Some(added), _, Some(last)) if added < last => "beside a compile",
        _ => AFTER_COMPILES,
    }
}

/// whether rustc's words name `dead_code`, which it spells as the flag that set it.
fn names_the_lint(text: &str) -> bool {
    text.contains("dead_code") || text.contains("dead-code")
}

/// the units `built` ran whose names `wanted` takes, by name, or `none`.
fn ran<H>(
    plan: &RustPlan,
    built: &shikumi_engine::Built<H>,
    wanted: impl Fn(&str) -> bool,
) -> String {
    let ran: Vec<&str> = plan
        .units()
        .iter()
        .zip(&built.units)
        .filter(|(unit, produced)| {
            wanted(&unit.name) && matches!(produced.outcome, shikumi_trace::Outcome::Ran { .. })
        })
        .map(|(unit, _)| unit.name.as_str())
        .collect();
    if ran.is_empty() {
        "none".to_owned()
    } else {
        ran.join(", ")
    }
}

/// a build script that writes code into `OUT_DIR`, with its package's directory listed in the
/// order the directory gives, and gives rustc a variable, and says it reads only itself.
const BUILD_SCRIPT: &str = r#"fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    let names: Vec<String> = std::fs::read_dir(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    std::fs::write(
        format!("{out}/generated.rs"),
        format!("pub const GENERATED: u32 = 7;\npub const LISTED_BY_SCRIPT: &str = {:?};\n", names.join(" ")),
    )
    .unwrap();
    println!("cargo::rustc-env=SHIKUMI_CONFORMANCE_VALUE=from the build script");
    let notes = if std::path::Path::new("notes/guide.md").exists() { "notes/" } else { "../../notes/" };
    println!("cargo::rustc-env=SHIKUMI_CONFORMANCE_NOTES={notes}");
    println!("cargo::rerun-if-changed=build.rs");
}
"#;

/// what the build script's crate reads from it: the generated code, the variable, and the file
/// its link reaches, through the path the build script picked.
const FROM_SCRIPT: &str = r#"include!(concat!(env!("OUT_DIR"), "/generated.rs"));
pub const FROM_SCRIPT: &str = env!("SHIKUMI_CONFORMANCE_VALUE");
pub const NOTES: &str = include_str!(concat!("../", env!("SHIKUMI_CONFORMANCE_NOTES"), "guide.md"));
"#;

/// a proc macro outside the workspace's members, so the cases that pick a crate by name don't
/// see it, which its user's crate loads.
const LISTER_MANIFEST: &str = "[package]\nname = \"lister\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
publish = false\n\n[lib]\nproc-macro = true\n";

/// the macro. it gives a constant naming the entries of the directory of the crate it's expanded
/// in, in the order the directory gives.
pub(crate) const LISTER: &str = r#"#[proc_macro]
pub fn listing(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let names: Vec<String> = std::fs::read_dir(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    format!("pub const LISTED_BY_MACRO: &str = {:?};", names.join(" ")).parse().unwrap()
}
"#;

/// what the crate takes from the macro.
const LISTED: &str = "lister::listing!();\n";

/// an integration test that reads a file of its package at run time through the directory
/// `env!` builds in, as a test reading its fixtures does. its compile reads `CARGO_MANIFEST_DIR`,
/// which its session has to survive, and its run has to find the file.
const AT_RUN_TIME: &str = r#"#[test]
fn reads_its_package_at_run_time() {
    let salt = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/salt")).unwrap();
    assert!(!salt.is_empty());
}
"#;

/// a binary that prints what its package's `shout.txt` held when it was compiled.
const SHOUT: &str = "fn main() {\n    print!(\"{}\", include_str!(\"../../shout.txt\"));\n}\n";

/// an integration test that runs its package's binary at the path `CARGO_BIN_EXE_shout` gives,
/// the binary's store path, and expects what `shout.txt` held when the test was compiled. a test
/// whose seeded compile kept an older binary's path runs that binary and fails.
const SHOUTS: &str = r#"#[test]
fn runs_the_binary_built_beside_it() {
    let ran = std::process::Command::new(env!("CARGO_BIN_EXE_shout")).output().unwrap();
    assert_eq!(String::from_utf8(ran.stdout).unwrap(), include_str!("../shout.txt"));
}
"#;

/// the name of the workspace's first crate, in name order, the hub every other crate reaches.
pub(crate) fn first_crate(root: &Path) -> Result<String, HarnessError> {
    crate_names(root)?
        .into_iter()
        .next()
        .ok_or_else(|| HarnessError::Usage("the workspace has no crates".to_owned()))
}

/// the name of the workspace's last crate, in name order, which no crate depends on, since a
/// generated crate depends only on crates of lower index.
pub(crate) fn top_crate(root: &Path) -> Result<String, HarnessError> {
    crate_names(root)?
        .pop()
        .ok_or_else(|| HarnessError::Usage("the workspace has no crates".to_owned()))
}

/// the workspace's crates' names, sorted.
fn crate_names(root: &Path) -> Result<Vec<String>, HarnessError> {
    let crates = root.join("crates");
    let mut names: Vec<String> = std::fs::read_dir(&crates)
        .map_err(io(&crates))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    Ok(names)
}

/// each generated crate's `src/lib.rs`.
pub(crate) fn plan_sources(root: &Path) -> Result<Vec<std::path::PathBuf>, HarnessError> {
    let crates = root.join("crates");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&crates).map_err(io(&crates))? {
        let lib = entry.map_err(io(&crates))?.path().join("src/lib.rs");
        if lib.is_file() {
            found.push(lib);
        }
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    // a harness that fails says why in the report, beside its failed line. that's what it printed
    // to its stdout and its stderr, so a run that fails a harness can be read without running it
    // again.
    #[test]
    fn a_failing_harness_s_output_is_in_the_report() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let harness = directory.path().join("harness");
        std::fs::write(
            &harness,
            "#!/bin/sh\necho 'left: \"first\"'\necho 'panicked at tests/shout.rs' >&2\nexit 101\n",
        )
        .unwrap();
        std::fs::set_permissions(&harness, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut report = Report::default();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_harness(
                "shout",
                &harness,
                directory.path(),
                "planted",
                &mut report,
            ))
            .unwrap();
        let rendered = report.render();
        assert!(!report.passed(), "{rendered}");
        assert!(
            rendered.contains("left: \\\"first\\\"")
                && rendered.contains("panicked at tests/shout.rs"),
            "the failing harness's output isn't in the report:\n{rendered}"
        );
    }
}
