//! the memory root against a real daemon and a real rustc, in a child of this harness that runs
//! in a user and mount namespace of its own, where a memory filesystem the run sizes is mounted
//! over `/dev/shm`. it talks to the daemon's socket itself, so it runs on the socket.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_engine::{Choice, Config, Engine, Plan, WorkPlace};
use shikumi_outputs::Generations;
use shikumi_state::Database;
use shikumi_state::memory::Machine;
use shikumi_testing::MEMORY;
use shikumi_trace::{Memory, Trace};
use shikumi_transport::StoreTransport;

use crate::HarnessError;
use crate::engine::{Child, Context, Said, engine_error};
use crate::report::Report;

/// the memory filesystem's size while it has room, the reserve's 2 GiB free and more. a size
/// only caps what's written, so it costs nothing until it's used.
const ROOMY: u64 = 4 << 30;
/// what's left free once the filesystem is made small, well under the reserve.
const SHORT: u64 = 64 << 20;
/// the slots the fall-back case's builds run with, so the most runs one of them places in memory
/// at once.
const SLOTS: NonZeroUsize = NonZeroUsize::new(4).expect("four isn't zero");
/// what the room check says of a machine that has the room.
const ENOUGH: &str = "enough";

/// whether `machine` has the room a build of [`SLOTS`] needs to place a run in memory for each
/// slot, by the engine's own line. under it every build drains, and the case's builds would read
/// `drained` without saying why. the error says the line against what the machine has.
fn room_for_the_case(machine: &Machine) -> Result<(), String> {
    let needed = shikumi_engine::near_reserve(SLOTS.get());
    match machine.available() {
        Some(available) if available >= needed => Ok(()),
        Some(available) => Err(format!(
            "{} MiB available, under the {} MiB a build of {SLOTS} slots needs to work in memory",
            available >> 20,
            needed >> 20
        )),
        None => Err("the machine's available memory can't be read".to_owned()),
    }
}

use crate::rust::io;

/// says, on stderr, what the memory filesystem at `path` and the machine have free, as `whose`,
/// beside the reserve and the bound a root there would compute.
fn say_room(whose: &str, path: &Path) {
    let machine = shikumi_state::memory::Machine::host();
    let Some(room) = shikumi_state::memory::room_at(path, &machine) else {
        eprintln!("memory: {whose} can't be read");
        return;
    };
    let mib = |bytes: u64| bytes >> 20;
    eprintln!(
        "memory: {whose}: {} MiB free of {} MiB; the machine has {} MiB available of {} MiB; the \
         reserve is {} MiB of each",
        mib(room.free),
        mib(room.size),
        mib(room.available),
        mib(room.total),
        mib(shikumi_state::memory::RESERVE)
    );
}

/// starts the memory child and reports what it checked.
pub(crate) async fn run(context: &Context<'_>, report: &mut Report) -> Result<(), HarnessError> {
    say_room(&format!("the guest's {MEMORY}"), Path::new(MEMORY));
    let mut command = crate::engine::child_command(Child::Memory, context.salt, context.work_dir)?;
    shikumi_testing::with_memory(&mut command, ROOMY);
    let output = shikumi_parallel::process::output(command)
        .await
        .map_err(engine_error)?;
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

/// the name the pair case's checks and readings go under.
const CASE: &str = "memory-pair";

/// the memory child's cases, through `store`:
///
/// - a workspace built through the Rust backend as its memory filesystem runs short and recovers;
/// - a rustc whose output doesn't fit there, which fails in its own words and runs again on disk;
/// - under each toolchain, a library's pair whose one process runs out of room;
/// - a registry crate's source unpacked in memory and listed.
pub(crate) async fn child<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    toolchains: &[shikumi_rust::Toolchain],
    socket: &Path,
) -> Result<(), HarnessError> {
    let toolchain = &toolchains[0];
    let work = crate::engine::child_work()?;
    shikumi_parallel::blocking({
        let work = work.clone();
        move || std::fs::create_dir_all(&work).map_err(io(&work))
    })
    .await?;
    fall_back(context, toolchain, socket, &work).await?;
    rustc_fills(store.clone(), context, &work).await?;
    for toolchain in toolchains {
        pair_fills(store.clone(), context, toolchain, &work).await?;
    }
    crate::registry_listing::run(store, context, toolchain, &work).await
}

/// a library whose pair's one process runs out of room in memory after a comment-only edit built
/// warm. the pair runs again on disk, placing what its rustc finished or compiling again as one
/// process. so a library compiled against its metadata and an executable linking it build, the
/// pair records its partner, and the next build reuses it whole. the same edited workspace built
/// by derivations, each unit from an empty session, links too.
async fn pair_fills<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    toolchain: &shikumi_rust::Toolchain,
    work: &Path,
) -> Result<(), HarnessError> {
    let tag = toolchain.rustc.store_name().as_str().to_owned();
    let case = work.join(format!("pair-{tag}"));
    let root = case.join("ws");
    // a run starts in memory only with a share of the filesystem free (`short_of_room` in the
    // engine), so the room left is at least what's in use, and the library's metadata holds a
    // constant a little larger than that room, which no run of it can write there.
    let free = used(Path::new(MEMORY))?.max(8 << 20) + (1 << 20);
    let big = free + (4 << 20);
    let a = format!(
        "pub const BIG: [u8; {big}] = [7; {big}];\n\npub fn a() -> u64 {{\n    u64::from(BIG[{big} - 1])\n}}\n"
    );
    crate::rust::three_crates(&root, context, a, toolchain).await?;
    let engine_dir = case.join("engine");
    let sessions = crate::rust::sessions_of(&engine_dir, &root);
    // the first build works on disk, so the memory filesystem holds nothing of it when the edit's
    // build starts there. it keeps its sessions in the worktree's slots, which the edit seeds from.
    let first =
        crate::rust::rust_engine(&store, &engine_dir, Choice::Edit, Some(sessions.clone())).await?;
    first
        .build(
            crate::rust::plan(context, toolchain, &root).await?,
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    drop(first);
    let database =
        Database::open(&engine_dir.join("state.sqlite"))?.with_boot(shikumi_state::Boot::host());
    let memory = Path::new(MEMORY).join(format!("pair-{tag}"));
    let (engine, _) = Engine::new(
        store.clone(),
        database.clone(),
        Config {
            dir: shikumi_derivation::StoreDir::default(),
            work_dir: WorkPlace {
                dir: memory.join("work"),
                disk: Some(engine_dir.join("work")),
            },
            slots: NonZeroUsize::MIN,
            choice: Choice::Edit,
            cache: shikumi_engine::Cache {
                dir: shikumi_cache::CacheDir::new(engine_dir.join("cache")),
                handed: WorkPlace {
                    dir: memory.join("handed"),
                    disk: Some(engine_dir.join("handed")),
                },
                locks: shikumi_state::locks::Locks::at(&engine_dir.join("locks")),
                fetching: shikumi_engine::Fetching::on_disk(engine_dir.join("fetches")),
            },
            sessions: Some(sessions),
            machine: None,
            cores: NonZeroUsize::new(4).expect("four isn't zero"),
        },
    )
    .await
    .map_err(engine_error)?;
    let build = |plan| crate::rust::build(&engine, plan);
    crate::rust::append(
        &root.join("a/src/lib.rs"),
        "// a trailing comment\n".to_owned(),
    )
    .await?;
    let edited = crate::rust::plan(context, toolchain, &root).await?;
    let unit = |name: &str| {
        edited
            .units()
            .iter()
            .position(|unit| unit.name == name)
            .ok_or_else(|| HarnessError::Usage(format!("the plan has no unit {name}")))
    };
    let (metadata, codegen) = (unit("a-0.1.0-metadata")?, unit("a-0.1.0-codegen")?);
    resize(free)?;
    let trace = Arc::new(Trace::start());
    let built = engine
        .build(edited.clone(), &trace, shikumi_trace::Chain::start())
        .await
        .map_err(engine_error);
    shikumi_testing::resize_memory(ROOMY).map_err(io(Path::new(MEMORY)))?;
    pair_read(
        &tag,
        &trace,
        (&edited, metadata, codegen),
        (&database, &engine_dir),
        context,
    )
    .await?;
    let built = match built {
        Ok(built) => built,
        Err(error) => {
            Said::checked(
                CASE,
                &format!("{tag}: a build whose library's one process ran out of room in memory"),
                "built",
                crate::rust::first_error(&error.to_string()),
            );
            return Ok(());
        }
    };
    Said::checked(
        CASE,
        &format!("{tag}: a build whose library's one process ran out of room in memory"),
        "built",
        "built",
    );
    Said::checked(
        CASE,
        &format!("{tag}: the build's memory filesystem"),
        "filled",
        if built.filled {
            "filled"
        } else {
            "not filled, so the case didn't run out of room"
        },
    );
    let ran_as_one = [metadata, codegen].iter().all(|&unit| {
        matches!(
            built.units[unit].outcome,
            shikumi_trace::Outcome::Ran {
                run: shikumi_trace::Run::OwnedSandbox { fused: true, .. },
                ..
            }
        )
    });
    Said::checked(
        CASE,
        &format!("{tag}: the library's two units"),
        "ran as one process",
        if ran_as_one {
            "ran as one process"
        } else {
            "ran apart"
        },
    );
    let (meta_out, code_out) = (
        built.units[metadata].output.clone(),
        built.units[codegen].output.clone(),
    );
    let looked = code_out.clone();
    let partners = database
        .read_blocking(move |read| read.partners(std::slice::from_ref(&looked)))
        .await?;
    Said::checked(
        CASE,
        &format!("{tag}: the library's codegen output's recorded partner"),
        "its metadata output",
        if partners.get(&code_out) == Some(&meta_out) {
            "its metadata output"
        } else {
            "another, or none"
        },
    );
    drop(built);
    let again = build(edited.clone()).await?;
    let reused = [metadata, codegen]
        .iter()
        .all(|&unit| matches!(again.units[unit].outcome, shikumi_trace::Outcome::Reused));
    Said::checked(
        CASE,
        &format!("{tag}: the next build of the library's pair"),
        "reused whole",
        if reused { "reused whole" } else { "ran" },
    );
    drop(again);
    let derivations =
        crate::rust::rust_engine(&store, &case.join("derivations"), Choice::Derivations, None)
            .await?;
    let derived = derivations
        .build(
            edited,
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await;
    Said::checked(
        CASE,
        &format!(
            "{tag}: the edited workspace built by derivations, each unit from an empty session"
        ),
        "built",
        match derived {
            Ok(_) => "built".to_owned(),
            Err(error) => error
                .to_string()
                .lines()
                .next()
                .unwrap_or("failed")
                .to_owned(),
        },
    );
    Ok(())
}

/// what the memory-pair case reads of its library's pair once the edit's build is done, whether or
/// not the build linked.
///
/// - on the case's stderr, each unit's outcome, why it ran again and what its run again did, from
///   the build's trace;
/// - whether the pair's two outputs, as the action index names them, hold the same metadata,
///   which they do only when one compile made both.
///
/// the trace doesn't say which release the metadata unit adopted, so the bytes say whether the
/// two came from one compile.
async fn pair_read(
    tag: &str,
    trace: &Trace,
    (plan, metadata, codegen): (&shikumi_rust::RustPlan, usize, usize),
    (database, engine_dir): (&Database, &Path),
    context: &Context<'_>,
) -> Result<(), HarnessError> {
    match trace.finish() {
        Ok(finished) => {
            for line in &finished.units {
                eprintln!(
                    "{CASE}: {tag}: {}: {:?}, ran again for {:?}, its run again {:?}",
                    line.unit.as_str(),
                    line.outcome,
                    line.ran_out,
                    line.again
                );
            }
        }
        Err(error) => eprintln!("{CASE}: {tag}: the edit's trace didn't finish: {error}"),
    }
    let mut derivations = Vec::new();
    for unit in [metadata, codegen] {
        if !plan.units()[unit].inputs.is_empty() {
            return Err(HarnessError::Usage(
                "the case's library has inputs another unit gives, which it doesn't read"
                    .to_owned(),
            ));
        }
        let action = plan.action(unit, &[]).map_err(engine_error)?;
        let derivation = action
            .derivation(context.dir)
            .map_err(|error| HarnessError::Usage(format!("a's derivation: {error}")))?;
        derivations.push(derivation.path().clone());
    }
    let looked = derivations.clone();
    let found = database
        .read_blocking(move |read| read.actions(&looked))
        .await?;
    let (Some(meta), Some(code)) = (found.get(&derivations[0]), found.get(&derivations[1])) else {
        Said::checked(
            CASE,
            &format!("{tag}: the library's two outputs, as the action index names them"),
            "both named",
            "not both named",
        );
        return Ok(());
    };
    let cache = shikumi_cache::CacheDir::new(engine_dir.join("cache"));
    let leasing = shikumi_cache::Leasing::new(shikumi_cache::Cache::new(cache, database.clone()));
    let at = leasing
        .located(context.dir, &[meta.clone(), code.clone()])
        .map_err(engine_error)?;
    let read = |dir: &PathBuf| std::fs::read(dir.join("liba.rmeta")).map_err(io(dir));
    let (metadata_bytes, codegen_bytes) = (read(&at[0])?, read(&at[1])?);
    let same = metadata_bytes == codegen_bytes;
    drop(leasing);
    Said::checked(
        CASE,
        &format!("{tag}: the library's metadata output and its codegen output's metadata"),
        "one compile's",
        if same {
            "one compile's"
        } else {
            "two compiles'"
        },
    );
    Ok(())
}

/// resizes the namespace's memory filesystem to hold what's in it and `free` more.
fn resize(free: u64) -> Result<(), HarnessError> {
    let memory = Path::new(MEMORY);
    shikumi_testing::resize_memory(used(memory)? + free).map_err(io(memory))
}

/// the bytes in use on the filesystem `path` is on.
fn used(path: &Path) -> Result<u64, HarnessError> {
    let room = shikumi_state::memory::space_at(path)
        .ok_or_else(|| HarnessError::Usage(format!("{} can't be read", path.display())))?;
    Ok(room.size.saturating_sub(room.free))
}

/// where a build's trace says its work was.
fn memory_of(trace: &Path) -> Result<String, HarnessError> {
    let text = std::fs::read_to_string(trace).map_err(io(trace))?;
    let lines = shikumi_trace::read(&text).map_err(engine_error)?;
    Ok(shikumi_trace::build_line(&lines).map_or_else(
        || "no build line".to_owned(),
        |build| {
            build
                .memory
                .map_or("null".to_owned(), |memory| memory.as_str().to_owned())
        },
    ))
}

/// what a build's trace says of the daemon processes that served it. that's whether its daemon
/// line gave a connection its process, or else what the reading had to go on.
fn daemon_of(trace: &Path) -> Result<String, HarnessError> {
    let text = std::fs::read_to_string(trace).map_err(io(trace))?;
    let lines = shikumi_trace::read(&text).map_err(engine_error)?;
    let Some(daemon) = shikumi_trace::build_line(&lines).and_then(|build| build.daemon.as_deref())
    else {
        return Ok("no daemon line".to_owned());
    };
    Ok(
        if daemon
            .connections
            .iter()
            .any(|connection| connection.served.is_some())
        {
            "a connection's process named".to_owned()
        } else {
            format!(
                "none named: {} open in the process, {} found, {} unread, {} in a form not read",
                daemon.open, daemon.found, daemon.unread, daemon.other_form
            )
        },
    )
}

/// the low-memory fall-back, on a workspace the Rust backend builds with this harness as its
/// owner. there are three builds, each after an edit. the filesystem is made small before the
/// second, which works on disk, and given its room back before the third, which works in memory
/// again.
/// the worktree's sessions rest in the user's cache throughout.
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
    let short = room_for_the_case(&Machine::host()).err();
    Said::checked(
        CASE,
        &format!("the machine's room for a build of {SLOTS} slots in memory"),
        ENOUGH,
        short.as_deref().unwrap_or(ENOUGH),
    );
    if short.is_some() {
        return Ok(());
    }
    let root = work.join("ws");
    let salt = format!("memory-{}", context.salt.as_str());
    crate::rust::workspace(&root, &salt, toolchain).await?;
    let owner = std::env::current_exe().map_err(engine_error)?;
    let cache = shikumi_cache::CacheDir::for_user().map_err(engine_error)?;
    let sessions = shikumi_rust::sessions_of(&cache, &root).dir;
    let generations = Generations::for_worktree(&root, NonZeroUsize::MIN);
    let lib = root
        .join("crates")
        .join(crate::rust::first_crate(&root)?)
        .join("src")
        .join("lib.rs");
    let steps: [(&str, Option<u64>, Memory); 3] = [
        ("the first build", None, Memory::Used),
        ("a build under the reserve", Some(SHORT), Memory::Short),
        ("a build once there's room again", Some(ROOMY), Memory::Used),
    ];
    for (n, (step, free, memory)) in steps.into_iter().enumerate() {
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
            slots: SLOTS,
            cores: NonZeroUsize::new(4).expect("four isn't zero"),
            keep: NonZeroUsize::new(2).expect("two isn't zero"),
            trace: Some(trace.clone()),
            rust_project: None,
            owner: Some(owner.clone()),
            interrupt: None,
            machine: shikumi_rust::Machine::here(),
        })
        .await
        .map_err(engine_error)?;
        Said::checked(
            CASE,
            &format!("where {step} worked"),
            memory.as_str(),
            memory_of(&trace)?,
        );
        // each pinned implementation's per-connection process is read from procfs as the build
        // ends. only a real daemon shows its form was read right.
        Said::checked(
            CASE,
            &format!("{step}: the daemon process that served it"),
            "a connection's process named",
            daemon_of(&trace)?,
        );
        let on_disk = std::fs::symlink_metadata(&sessions).is_ok_and(|meta| meta.is_dir());
        // every step leaves the worktree's sessions at rest in the cache, wherever it worked.
        Said::checked(
            CASE,
            &format!("{step}: the worktree's sessions on disk"),
            true.to_string(),
            on_disk.to_string(),
        );
        let executables = std::mem::take(&mut built.executables);
        drop(built);
        // a test that reads its package at run time reads the package's source in the store,
        // which the owner adds when the build handed it over.
        shikumi_engine::wait_for_owner(&generations)
            .await
            .map_err(engine_error)?;
        for executable in executables.iter().filter(|executable| executable.test) {
            let mut test = std::process::Command::new(&executable.path);
            test.current_dir(&executable.directory);
            let ran = shikumi_parallel::process::output(test)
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
/// than the output takes. without a disk to go on in, the build fails with rustc's own words for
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
        let cache = shikumi_cache::CacheDir::new(work.join("cache"));
        async move {
            let database = Database::open(&database)?.with_boot(shikumi_state::Boot::host());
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
                    cache: shikumi_engine::Cache {
                        dir: cache,
                        handed,
                        locks: shikumi_state::locks::Locks::at(&work.join("locks")),
                        fetching: shikumi_engine::Fetching::on_disk(work.join("fetches")),
                    },
                    sessions: None,
                    machine: None,
                    cores: NonZeroUsize::new(4).expect("four isn't zero"),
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
        shikumi_cache::CacheDir::new(work.join("cache")),
        &built.units[0].output,
    );
    let database =
        Database::open(&work.join("state.sqlite"))?.with_boot(shikumi_state::Boot::host());
    let reading = shikumi_cache::Leasing::new(shikumi_cache::Cache::new(cache, database));
    let at = reading
        .located(context.dir, std::slice::from_ref(output))
        .map_err(engine_error)?;
    let size = tree_size(&at[0])?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// a machine whose meminfo, under `directory`, says `available` bytes are available.
    fn planted(directory: &Path, available: u64) -> Machine {
        let meminfo = directory.join("meminfo");
        std::fs::write(
            &meminfo,
            format!(
                "MemTotal:       {} kB\nMemAvailable:   {} kB\n",
                (available >> 10) * 2,
                available >> 10
            ),
        )
        .unwrap();
        Machine::at(&meminfo)
    }

    // a VM sized under the engine's line read `used` against `drained` on every step that
    // expected memory, naming nothing. the check names the line and what the machine had.
    #[test]
    fn a_machine_under_the_line_fails_the_case_naming_it() {
        let directory = tempfile::tempdir().unwrap();
        let needed = shikumi_engine::near_reserve(SLOTS.get());
        let short = room_for_the_case(&planted(directory.path(), needed - (1 << 20)))
            .expect_err("a machine a MiB under the line has no room");
        assert_eq!(
            short,
            format!(
                "{} MiB available, under the {} MiB a build of 4 slots needs to work in memory",
                (needed >> 20) - 1,
                needed >> 20
            )
        );
    }

    #[test]
    fn a_machine_at_the_line_has_room() {
        let directory = tempfile::tempdir().unwrap();
        let needed = shikumi_engine::near_reserve(SLOTS.get());
        assert_eq!(
            room_for_the_case(&planted(directory.path(), needed)),
            Ok(())
        );
    }
}
