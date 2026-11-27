//! the memory root against a real daemon and a real rustc, in a child of this harness that runs
//! in a user and mount namespace of its own, where a memory filesystem the run sizes is mounted
//! over `/dev/shm`. a workspace built through the Rust backend works in memory, leaves it when a
//! build starts under the reserve, still builds and passes its tests, and comes back once its
//! owner finds room. and a rustc whose output doesn't fit in the memory filesystem fails there in
//! its own words, which the engine reads as a full filesystem and runs again on disk. it talks to
//! the daemon's socket itself, so it runs on the socket.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_engine::{Choice, Config, Engine, WorkPlace};
use shikumi_outputs::Generations;
use shikumi_state::Database;
use shikumi_testing::MEMORY;
use shikumi_trace::{Line, Trace};
use shikumi_transport::StoreTransport;

use crate::HarnessError;
use crate::engine::{Child, Context, Said, engine_error};
use crate::report::Report;

/// the memory filesystem's size while it has room: the reserve's 2 GiB free, and more. a size
/// only caps what's written, so it costs nothing until it's used.
const ROOMY: u64 = 4 << 30;
/// what's left free once the filesystem is made small: well under the reserve.
const SHORT: u64 = 64 << 20;

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> HarnessError + '_ {
    move |error| HarnessError::Usage(format!("{}: {error}", path.display()))
}

/// says, on stderr, what the memory filesystem at `path` and the machine have free, as `whose`,
/// beside the reserve and the bound a root there would compute.
fn say_room(whose: &str, path: &Path) {
    let Some(room) = shikumi_state::memory::room_at(path) else {
        eprintln!("memory: {whose} can't be read");
        return;
    };
    let mib = |bytes: u64| bytes >> 20;
    eprintln!(
        "memory: {whose}: {} MiB free of {} MiB; the machine has {} MiB available of {} MiB; the \
         reserve is {} MiB of each, and the bound is {} MiB",
        mib(room.free),
        mib(room.size),
        mib(room.available),
        mib(room.total),
        mib(shikumi_state::memory::RESERVE),
        mib(room.bound())
    );
}

/// starts the memory child and reports what it checked.
pub(crate) async fn run(context: &Context<'_>, report: &mut Report) -> Result<(), HarnessError> {
    say_room(&format!("the guest's {MEMORY}"), Path::new(MEMORY));
    let mut command = crate::engine::child_command(Child::Memory, context.salt, context.work_dir)?;
    shikumi_testing::with_memory(command.as_std_mut(), ROOMY);
    let output = command.output().await.map_err(engine_error)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        return Err(engine_error(format!(
            "the memory child failed, {}: {stdout}",
            output.status
        )));
    }
    for line in stdout.lines().filter(|line| line.starts_with('{')) {
        for said in Said::read(line)? {
            let Said::Checked {
                case,
                check,
                expected,
                observed,
            } = said
            else {
                return Err(engine_error(format!(
                    "the memory child said {line:?}, which isn't a check"
                )));
            };
            report.push(case, check, expected, observed);
        }
    }
    Ok(())
}

/// the memory child's cases, through `store`.
pub(crate) async fn child<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    toolchain: &shikumi_rust::Toolchain,
    socket: &Path,
) -> Result<(), HarnessError> {
    let work = crate::engine::child_work()?;
    shikumi_parallel::blocking({
        let work = work.clone();
        move || std::fs::create_dir_all(&work).map_err(io(&work))
    })
    .await?;
    fall_back(context, toolchain, socket, &work).await?;
    rustc_fills(store, context, &work).await
}

/// resizes the namespace's memory filesystem to hold what's in it and `free` more.
fn resize(free: u64) -> Result<(), HarnessError> {
    let memory = Path::new(MEMORY);
    shikumi_testing::resize_memory(used(memory)? + free).map_err(io(memory))
}

/// the bytes in use on the filesystem `path` is on.
fn used(path: &Path) -> Result<u64, HarnessError> {
    let room = shikumi_state::memory::room_at(path)
        .ok_or_else(|| HarnessError::Usage(format!("{} can't be read", path.display())))?;
    Ok(room.size.saturating_sub(room.free))
}

/// where a build's trace says its work was.
fn memory_of(trace: &Path) -> Result<String, HarnessError> {
    let text = std::fs::read_to_string(trace).map_err(io(trace))?;
    let lines = shikumi_trace::read(&text).map_err(engine_error)?;
    Ok(lines
        .iter()
        .find_map(|line| match line {
            Line::Build(build) => Some(
                build
                    .memory
                    .map_or("null".to_owned(), |memory| memory.as_str().to_owned()),
            ),
            _ => None,
        })
        .unwrap_or_else(|| "no build line".to_owned()))
}

/// the low-memory fall-back and the move back, on a workspace the Rust backend builds with this
/// harness as its owner: four builds, each after an edit, with the filesystem made small before
/// the second and given its room back before the third.
async fn fall_back(
    context: &Context<'_>,
    toolchain: &shikumi_rust::Toolchain,
    socket: &Path,
    work: &Path,
) -> Result<(), HarnessError> {
    const CASE: &str = "memory-fall-back";
    // what the reserve and the bound are held to as the case starts, so a first build that reads
    // short says why.
    say_room(
        &format!("the case's {MEMORY}, its namespace's own"),
        Path::new(MEMORY),
    );
    let root = work.join("ws");
    let salt = format!("memory-{}", context.salt.as_str());
    crate::rust::workspace(&root, &salt, toolchain).await?;
    let owner = std::env::current_exe().map_err(engine_error)?;
    let sessions = shikumi_rust::sessions_dir(&root);
    let generations = Generations::for_worktree(&root, NonZeroUsize::MIN);
    let lib = root
        .join("crates")
        .join(crate::rust::first_crate(&root)?)
        .join("src")
        .join("lib.rs");
    let steps: [(&str, Option<u64>, &str, bool); 4] = [
        ("the first build", None, "used", true),
        ("a build under the reserve", Some(SHORT), "short", false),
        (
            "a build once there's room again",
            Some(ROOMY),
            "short",
            false,
        ),
        ("the build after its owner found room", None, "used", true),
    ];
    for (n, (step, free, memory, linked)) in steps.into_iter().enumerate() {
        if let Some(free) = free {
            if free == ROOMY {
                shikumi_testing::resize_memory(ROOMY).map_err(io(Path::new(MEMORY)))?;
            } else {
                resize(free)?;
            }
        }
        crate::rust::append(&lib, format!("\npub fn edited_{n}() -> u32 {{ {n} }}\n")).await?;
        let trace = work.join(format!("build-{n}.trace"));
        let mut built = shikumi_rust::build(shikumi_rust::Request {
            manifest: root.join("Cargo.toml"),
            selection: shikumi_rust::Selection::Tests,
            toolchain: toolchain.clone(),
            socket: socket.to_owned(),
            choice: Choice::Edit,
            slots: NonZeroUsize::new(4).expect("four isn't zero"),
            keep: NonZeroUsize::new(2).expect("two isn't zero"),
            trace: Some(trace.clone()),
            rust_project: None,
            owner: Some(owner.clone()),
            interrupt: None,
        })
        .await
        .map_err(engine_error)?;
        Said::checked(
            CASE,
            &format!("where {step} worked"),
            memory,
            memory_of(&trace)?,
        );
        let is_link =
            std::fs::symlink_metadata(&sessions).is_ok_and(|meta| meta.file_type().is_symlink());
        Said::checked(
            CASE,
            &format!("{step}: the worktree's sessions in memory"),
            linked.to_string(),
            is_link.to_string(),
        );
        let executables = std::mem::take(&mut built.executables);
        drop(built);
        // the owner's last work is the root's upkeep, which moves the worktree back once it fits;
        // and a test that reads its package at run time reads the package's source in the store,
        // which the owner adds when the build handed it over.
        shikumi_engine::wait_for_owner(&generations)
            .await
            .map_err(engine_error)?;
        // the owner measured the worktree's sessions; past the bound, the first build's would
        // go out, which isn't what this case checks.
        let root = shikumi_state::memory::Root::find();
        let size = root
            .as_ref()
            .and_then(|root| root.records().ok())
            .and_then(|records| {
                records
                    .into_iter()
                    .find(|record| record.sessions == sessions)
            })
            .map(|record| record.size);
        let bound = root.and_then(|root| root.room()).map(|room| room.bound());
        eprintln!(
            "{CASE}: after {step}, the worktree's sessions take {} MiB against a bound of {} MiB",
            size.map_or("an unmeasured".to_owned(), |size| (size >> 20).to_string()),
            bound.map_or("no".to_owned(), |bound| (bound >> 20).to_string())
        );
        for executable in executables.iter().filter(|executable| executable.test) {
            let ran = tokio::process::Command::new(&executable.path)
                .current_dir(&executable.directory)
                .output()
                .await
                .map_err(io(&executable.path))?;
            if !ran.status.success() {
                eprintln!(
                    "{CASE}: {step}: {} failed:\n{}{}",
                    executable.target,
                    String::from_utf8_lossy(&ran.stdout),
                    String::from_utf8_lossy(&ran.stderr)
                );
            }
            Said::checked(
                CASE,
                &format!("{step}: {}'s test harness runs", executable.target),
                "exit status: 0",
                ran.status.to_string(),
            );
        }
    }
    Ok(())
}

/// rustc in the owned sandbox, with its output's directory on a memory filesystem with less free
/// than the output takes: without a disk to go on in, the build fails with rustc's own words for
/// it, and with one, the build succeeds. which way placement sends the run beside a disk is the
/// engine's own tests' to check, since a crate this small is sent to disk before it starts.
async fn rustc_fills<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    work: &Path,
) -> Result<(), HarnessError> {
    const CASE: &str = "memory-rustc";
    let krate = crate::engine::fixture_crate(store.as_ref(), context.dir, context.salt).await?;
    let plan = |tag: &str| {
        Arc::new(crate::engine::one_crate(
            context.salt,
            context.system,
            context.tools,
            krate.clone(),
            tag,
        ))
    };
    let engine = |work_dir: PathBuf, disk: Option<PathBuf>| {
        let (store, database) = (store.clone(), work.join("state.sqlite"));
        let cache = shikumi_state::CacheDir::new(work.join("cache"));
        async move {
            let database = Database::open(&database)?;
            // the front tier is beside the work directory on each filesystem, as a placed
            // build's is, so a build's directory moves there by a rename.
            let handed = WorkPlace {
                dir: work_dir.with_file_name("handed"),
                disk: disk.as_ref().map(|disk| disk.with_file_name("handed")),
            };
            Engine::new(
                store,
                database,
                Config {
                    dir: shikumi_derivation::StoreDir::default(),
                    work_dir: WorkPlace {
                        dir: work_dir,
                        disk,
                    },
                    slots: NonZeroUsize::MIN,
                    choice: Choice::Edit,
                    cache: shikumi_engine::Cache { dir: cache, handed },
                    sessions: None,
                },
            )
            .await
            .map(|(engine, _)| engine)
            .map_err(engine_error)
        }
    };
    // how much the output takes, from a build on disk.
    let sized = engine(work.join("sized"), None).await?;
    let built = sized
        .build(
            plan("sized"),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    // the owned build's output is its cache's, beside the engine's work directory, measured
    // under a lease so the owner can't land it from under the walk.
    let (cache, output) = (
        shikumi_state::CacheDir::new(work.join("cache")),
        &built.units[0].output,
    );
    let database = Database::open(&work.join("state.sqlite"))?;
    let reading = shikumi_engine::Leasing::new(cache.clone());
    let rows = reading
        .read(&database, std::slice::from_ref(output))
        .map_err(engine_error)?;
    let size = match rows.get(output) {
        Some(row) => tree_size(&row.copy(&cache))?,
        None => tree_size(&PathBuf::from(context.dir.display(output)))?,
    };
    drop(reading);
    drop((built, sized));
    let memory = Path::new(MEMORY).join("rustc");
    for (tag, disk) in [("alone", None), ("beside-disk", Some(work.join("disk")))] {
        let engine = engine(memory.join(tag), disk.clone()).await?;
        // a filesystem with half the output's room left once the engine has made its directories.
        resize(size / 2)?;
        let built = engine
            .build(
                plan(tag),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await;
        match (disk, built) {
            (None, Err(error)) => {
                let said = error.to_string();
                let words = said
                    .lines()
                    .find(|line| line.contains(shikumi_engine::NO_SPACE))
                    .unwrap_or("");
                eprintln!("{CASE}: rustc alone in a full memory filesystem said: {said}");
                Said::checked(
                    CASE,
                    "rustc's words for a full memory filesystem",
                    "names it",
                    if words.is_empty() {
                        "doesn't name it"
                    } else {
                        "names it"
                    },
                );
            }
            (None, Ok(_)) => Said::checked(
                CASE,
                "rustc alone in a full memory filesystem",
                "fails",
                format!("built: its output of {size} bytes fit"),
            ),
            (Some(_), built) => Said::checked(
                CASE,
                "a build whose memory filled, with a disk to go on in",
                "built",
                match &built {
                    Ok(_) => "built".to_owned(),
                    Err(error) => format!("failed: {error}"),
                },
            ),
        }
        shikumi_testing::resize_memory(ROOMY).map_err(io(Path::new(MEMORY)))?;
    }
    Ok(())
}

/// the bytes the files under `path` hold.
fn tree_size(path: &Path) -> Result<u64, HarnessError> {
    let meta = std::fs::symlink_metadata(path).map_err(io(path))?;
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    let mut size = 0;
    for entry in std::fs::read_dir(path).map_err(io(path))? {
        size += tree_size(&entry.map_err(io(path))?.path())?;
    }
    Ok(size)
}
