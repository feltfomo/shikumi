//! `shikumi-rust-builder`, the program every Rust unit's action runs, under the owned sandbox or a
//! daemon's alike, with the unit's output at `$out`. its working directory is `/build` in either
//! sandbox, and the one it's given where a daemon doesn't sandbox.
//! each subcommand is a [`shikumi_rust_builder::Command`].

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use shikumi_rust_builder::Command as Builder;

use shikumi_rust_builder::{
    AS_RUSTC, BuilderStep, Compile, DIRECTIVES, Directive, FINISHED, Kind, LinkTarget, Node,
    OUT_DIR, OUT_TOKEN, PLACE, RELEASE, RELEASED, RUSTC_WORK, RunBuildScript, SEPARATOR, SOURCE,
    SOURCE_READS, Stage, TOOL_RAN, canonicalize_file, compile_env, envify, last_string,
    monotonic_ns, named_in, parse, place_output, record_env_reads, recorded, relative_within,
    render, source_reads,
};

/// where rustc writes, named the same for every build of a unit. rustc hashes its `--out-dir` as
/// given into the dependency graph, so a changed one leaves none of a session's codegen reusable
/// (`OutputFilenames`, rustc_session/src/config.rs, read by every codegen unit's target machine in
/// rustc_codegen_llvm/src/back/write.rs, the same at 1.99.0 and 1.100.0). the name is a link in
/// [`Compile::names_dir`]. in a sandbox that's the store directory, the slot's memory under the
/// owned one, so nothing rustc writes lands there. no store path or named input has this name.
const RUSTC_OUT: &str = ".rustc-out";

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match run(args) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("shikumi-rust-builder: {message}");
            ExitCode::from(2)
        }
    }
}

fn run(args: Vec<OsString>) -> Result<ExitCode, String> {
    // standing in for rustc for a planning cargo, as `AS_RUSTC` says.
    if let Some(rustc) = std::env::var_os(AS_RUSTC) {
        let error = Command::new(rustc)
            .args(args)
            .env_remove(AS_RUSTC)
            .env_remove("RUSTC_BOOTSTRAP")
            .exec();
        return Err(format!("running rustc: {error}"));
    }
    let at = args
        .iter()
        .position(|arg| arg == SEPARATOR)
        .ok_or("no separator before the program")?;
    let own: Vec<String> = args[..at]
        .iter()
        .map(|arg| {
            arg.to_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{arg:?} isn't UTF-8"))
        })
        .collect::<Result<_, _>>()?;
    let mut program = args[at + 1..].iter().cloned();
    let path = PathBuf::from(program.next().ok_or("no program after the separator")?);
    let program_args: Vec<OsString> = program.collect();
    match Builder::parse(&own)? {
        Builder::Compile(compile) => {
            let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
            let here = cwd
                .to_str()
                .ok_or_else(|| format!("{} isn't UTF-8", cwd.display()))?;
            let program_args = program_args
                .into_iter()
                .map(|arg| {
                    arg.into_string()
                        .map_err(|arg| format!("{arg:?} isn't UTF-8"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let (compile, program_args) = compile.moved(program_args, here);
            let program_args: Vec<OsString> =
                program_args.into_iter().map(OsString::from).collect();
            // whether to place is the engine's to say, never anything found in the session.
            let placing = std::env::var_os(PLACE).is_some();
            self::compile(
                &compile,
                &output_dir()?,
                &cwd,
                &path,
                &program_args,
                placing,
            )
        }
        Builder::RunBuildScript(script) => {
            let mut steps = Steps::default();
            run_build_script(&script, &output_dir()?, &path, &program_args, &mut steps)
        }
        Builder::Wait => wait(&path, &program_args),
    }
}

/// runs `program` with the builder's own streams and gives its exit code, or a failure naming
/// the signal that killed it.
fn wait(program: &Path, args: &[OsString]) -> Result<ExitCode, String> {
    let token = token(std::env::var_os("CARGO_MAKEFLAGS"))?;
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|e| format!("running {}: {e}", program.display()))?;
    drop(token);
    match (status.code(), status.signal()) {
        (Some(code), _) => Ok(ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX))),
        (None, Some(signal)) => Err(format!(
            "{} was killed by signal {signal}",
            program.display()
        )),
        (None, None) => Err(format!("{} ended without a status", program.display())),
    }
}

fn output_dir() -> Result<PathBuf, String> {
    std::env::var_os("out")
        .map(PathBuf::from)
        .ok_or_else(|| "`out` isn't set".to_owned())
}

/// whether a link argument for `target` reaches this compile.
fn applies(compile: &Compile, target: &LinkTarget) -> bool {
    match target {
        LinkTarget::All => true,
        LinkTarget::Bins => compile.kind == Kind::Bin,
        LinkTarget::Bin(name) => compile.kind == Kind::Bin && *name == compile.target,
        LinkTarget::Tests => compile.kind == Kind::Test,
        LinkTarget::Cdylib | LinkTarget::Benches | LinkTarget::Examples => false,
    }
}

/// the tool's run, rustc's or a build script's, and the builder's own steps around it, each by
/// when it ended, told on one [`TOOL_RAN`] line as `compile` or `run-build-script` returns,
/// however it returns. only a run that started its tool tells one.
#[derive(Debug, Default)]
struct Steps {
    ran: Option<(u64, u64)>,
    ends: Vec<(BuilderStep, u64)>,
    /// from reading rustc's notice that a fused pair's metadata is written to saying it's
    /// released, inside rustc's run.
    release: Option<(u64, u64)>,
    /// whether the tool exited with success.
    finished: bool,
}

impl Steps {
    fn end(&mut self, step: BuilderStep) {
        self.ends.push((step, monotonic_ns()));
    }

    /// the [`TOOL_RAN`] line, once a tool ran.
    fn line(&self) -> Option<String> {
        let (started, ended) = self.ran?;
        let mut line = format!("{TOOL_RAN} {started} {ended}");
        for (step, at) in &self.ends {
            line.push_str(&format!(" {}={at}", step.name()));
        }
        if let Some((read, released)) = self.release {
            line.push_str(&format!(" {RELEASE}={read}:{released}"));
        }
        if self.finished {
            line.push_str(&format!(" {FINISHED}"));
        }
        line.push('\n');
        Some(line)
    }
}

impl Drop for Steps {
    fn drop(&mut self) {
        if let Some(line) = self.line() {
            // one write, so nothing else the builder prints lands inside the line.
            let _ = io::stderr().write_all(line.as_bytes());
        }
    }
}

/// compiles into the output `out`, from the run's working directory `cwd`. it runs rustc in a work
/// directory of its own, inside the output or, with a session, inside the session. it moves what
/// rustc wrote into place, each rlib made canonical ([`shikumi_rust_builder::canonicalize`]), and
/// removes the rest.
///
/// - with `--stage metadata` it stops rustc once the `.rmeta` is written, keeping only that. it's
///   how a derivation gives a crate's metadata on stable rustc, the same command as the full
///   compile, so the same crate hash, cut short.
/// - with `--stage full` it lets rustc finish, and says [`shikumi_rust_builder::RELEASED`] once
///   the `.rmeta` is in the output. that's when the owned sandbox hands a fused pair's metadata
///   unit its output.
/// - told [`shikumi_rust_builder::PLACE`], it places what an earlier run's rustc finished in the
///   session, and starts no rustc.
/// - with `--source` it reads the package's source through a link at a fixed path, and records
///   what rustc read of it beside the `.rmeta` ([`shikumi_rust_builder::SOURCE_READS`]).
/// - with `--incremental` it leaves rustc's session where the engine can keep it
///   ([`shikumi_rust_builder::record_env_reads`]).
///
/// its action names only the crate's direct libraries, with their nodes
/// ([`shikumi_rust_builder::Node`]), and it gives rustc every library those reach.
fn compile(
    compile: &Compile,
    out: &Path,
    cwd: &Path,
    program: &Path,
    args: &[OsString],
    placing: bool,
) -> Result<ExitCode, String> {
    let mut steps = Steps::default();
    steps.end(BuilderStep::Start);
    let incremental = compile.incremental.as_deref();
    if placing && (compile.stage, incremental.is_some()) != (Stage::Full, true) {
        return Err(
            "told to place a finished compile's work, which only a full compile with a \
                    session keeps"
                .to_owned(),
        );
    }
    let store = out.parent().ok_or("an output that isn't in a store")?;
    let names = compile.names_dir(cwd, store);
    let (named, work) = work_dirs(out, (cwd, names), compile.stage, incremental)?;
    steps.end(BuilderStep::WorkDirs);
    if let Some(source) = &compile.source {
        let link = cwd.join(SOURCE);
        std::os::unix::fs::symlink(source, &link)
            .map_err(|e| format!("linking {}: {e}", link.display()))?;
    }
    steps.end(BuilderStep::SourceLink);
    if placing {
        let released = release_finished(compile, cwd, &work, out)?;
        place_work(compile, (out, cwd), (&named, &work), released, &mut steps)?;
        return Ok(ExitCode::SUCCESS);
    }
    let reached = reach(compile, names)?;
    steps.end(BuilderStep::Reach);
    // a daemon's builder gets each library only at its store path, so the builder links each where
    // rustc reads it, in a directory of its build's own ([`Compile::names_dir`]). the
    // owned sandbox has bound it there already. rustc 1.99.0 and 1.100.0 hash nothing of where
    // they read one (`--extern` and `-L` are untracked options) under a derivation, whose runs
    // start empty.
    for (path, input) in &reached.libraries {
        match fs::symlink_metadata(path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                std::os::unix::fs::symlink(input, path)
                    .map_err(|e| format!("linking {path}: {e}"))?;
            }
            Err(error) => return Err(format!("{path}: {error}")),
        }
    }
    steps.end(BuilderStep::LibraryLinks);
    let mut command = Command::new(program);
    command.args(args);
    // by the path each is named at, which is its unit's name, so an edit leaves the order rustc
    // is given them in as it was.
    for path in reached.libraries.keys() {
        command.arg("-L").arg(format!("dependency={path}"));
    }
    if let Some(dir) = incremental {
        // a seed's reads are what the run it came from read. this run's are written only once it
        // finishes, so one stopped part way leaves none and nothing keeps its session.
        match fs::remove_file(Path::new(dir).join(shikumi_rust_builder::READS)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(format!("{dir}: {error}"));
            }
            _ => {}
        }
        command.arg(format!("-Cincremental={dir}"));
    }
    // whether a build script names a library, a search directory or a link argument for this
    // link. the script is its own, or a library's whose run it searches, whose `rustc-link-lib`
    // reaches the link through that library's rlib. only a link no script names anything for has
    // exactly the toolchain's own rpath, which `Rpath` gives.
    let mut scripts_name = false;
    if let Some(run) = compile.build_script.as_deref().map(Path::new) {
        let directives = recorded(run)?;
        command.envs(compile_env(run, &directives));
        for directive in directives {
            match directive {
                Directive::Cfg(value) => {
                    command.arg("--cfg").arg(value);
                }
                Directive::CheckCfg(value) => {
                    command.arg("--check-cfg").arg(value);
                }
                // given above, with OUT_DIR, by `compile_env`.
                Directive::Env(..) => {}
                Directive::LinkLib(value) => {
                    scripts_name = true;
                    command.arg("-l").arg(value);
                }
                Directive::LinkSearch(value) => {
                    scripts_name = true;
                    command.arg("-L").arg(value);
                }
                Directive::LinkArg(target, value) => {
                    if applies(compile, &target) {
                        scripts_name = true;
                        command.arg(format!("-Clink-arg={value}"));
                    }
                }
                // a dependent's, and the backend's for deciding when the run is done again.
                Directive::Metadata(..)
                | Directive::RerunIfChanged(..)
                | Directive::RerunIfEnvChanged(..) => {}
            }
        }
    }
    for run in &reached.searched {
        for directive in recorded(Path::new(run))? {
            match directive {
                Directive::LinkSearch(value) => {
                    scripts_name = true;
                    command.arg("-L").arg(value);
                }
                Directive::LinkLib(_) => scripts_name = true,
                _ => {}
            }
        }
    }
    if let Some(rpath) = compile.rpath.as_ref().filter(|_| !scripts_name) {
        rpath.give(&mut command);
    }
    command
        .arg("--out-dir")
        .arg(&named)
        .stdin(Stdio::null())
        .stderr(Stdio::piped());
    jobserver(&mut command)?;
    steps.end(BuilderStep::Command);
    let token = token(std::env::var_os("CARGO_MAKEFLAGS"))?;
    steps.end(BuilderStep::Token);
    let started = monotonic_ns();
    let mut child = command
        .spawn()
        .map_err(|e| format!("running {}: {e}", program.display()))?;
    let stderr = BufReader::new(child.stderr.take().expect("stderr is piped"));
    let mut released = false;
    for line in stderr.lines() {
        let line = line.map_err(|e| format!("reading rustc's messages: {e}"))?;
        if !line.starts_with('{') {
            eprintln!("{line}");
            continue;
        }
        if line.contains("\"$message_type\":\"artifact\"") {
            if last_string(&line, "emit").as_deref() != Some("metadata") || released {
                continue;
            }
            let read = monotonic_ns();
            let artifact = PathBuf::from(
                last_string(&line, "artifact").ok_or("an artifact notice without its path")?,
            );
            release(compile, cwd, (&work, &artifact), out)?;
            released = true;
            match compile.stage {
                // the rest of the run would only be codegen, which this stage doesn't give.
                Stage::Metadata => {
                    let _ = child.kill();
                }
                // one write, so nothing rustc prints lands inside the line.
                Stage::Full => {
                    let _ = io::stderr().write_all(format!("{RELEASED}\n").as_bytes());
                }
            }
            steps.release = Some((read, monotonic_ns()));
        } else if let Some(rendered) = last_string(&line, "rendered") {
            eprint!("{rendered}");
        }
    }
    let status = child
        .wait()
        .map_err(|e| format!("waiting for rustc: {e}"))?;
    let ended = monotonic_ns();
    drop(token);
    steps.ran = Some((started, ended));
    steps.finished = status.success();
    if compile.stage == Stage::Metadata {
        fs::remove_file(&named).map_err(|e| format!("removing {}: {e}", named.display()))?;
        return if released {
            Ok(ExitCode::SUCCESS)
        } else {
            eprintln!("shikumi-rust-builder: rustc ended without writing its metadata");
            Ok(exit_code(status))
        };
    }
    if !status.success() {
        return Ok(exit_code(status));
    }
    place_work(compile, (out, cwd), (&named, &work), released, &mut steps)?;
    Ok(ExitCode::SUCCESS)
}

/// puts the `.rmeta` rustc wrote at `artifact`, in its work directory `work`, in the output `out`,
/// with what the compile read beside it.
fn release(
    compile: &Compile,
    cwd: &Path,
    (work, artifact): (&Path, &Path),
    out: &Path,
) -> Result<(), String> {
    let name = artifact
        .file_name()
        .ok_or("an artifact notice naming no file")?;
    fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    // a copy, never a link. rustc links the finished metadata into its session, which the output
    // may share no inode with, as `place_output` says.
    fs::copy(artifact, out.join(name))
        .map(drop)
        .map_err(|e| format!("releasing {}: {e}", artifact.display()))?;
    // rustc wrote its dep-info, whole, before it began the metadata (`run_compiler`, at 1.99.0 and
    // 1.100.0).
    write_reads(compile, cwd, work, out)
}

/// releases the `.rmeta` an earlier run's rustc finished in `work`, if it wrote one, and says so
/// as a compile does once it's in the output, so a fused pair's metadata unit still waiting on
/// the pair has it. whether one was released.
fn release_finished(
    compile: &Compile,
    cwd: &Path,
    work: &Path,
    out: &Path,
) -> Result<bool, String> {
    let entries = fs::read_dir(work).map_err(|e| format!("{}: {e}", work.display()))?;
    let mut metadata = None;
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|e| e == "rmeta") {
            metadata = Some(path);
        }
    }
    let Some(metadata) = metadata else {
        return Ok(false);
    };
    release(compile, cwd, (work, &metadata), out)?;
    let _ = io::stderr().write_all(format!("{RELEASED}\n").as_bytes());
    Ok(true)
}

/// places what a compile's rustc finished in `work` into the output `out`, the reads beside it,
/// and leaves the session as rustc left it once the work and the name `named` are gone.
/// `released` says the `.rmeta` is in the output already.
fn place_work(
    compile: &Compile,
    (out, cwd): (&Path, &Path),
    (named, work): (&Path, &Path),
    released: bool,
    steps: &mut Steps,
) -> Result<(), String> {
    let incremental = compile.incremental.as_deref();
    move_outputs(work, out, released)?;
    steps.end(BuilderStep::MoveOutputs);
    if !released {
        write_reads(compile, cwd, work, out)?;
    }
    // with a session, the work is inside it, and the session is kept as rustc left it once the
    // work is gone.
    let read = match incremental {
        Some(_) => Some(dep_info(work)?),
        None => None,
    };
    steps.end(BuilderStep::Reads);
    remove_work(work)?;
    steps.end(BuilderStep::WorkRemoval);
    if let (Some(dir), Some(read)) = (incremental, &read) {
        record_env_reads(Path::new(dir), read)
            .map_err(|e| format!("recording what the session read in {dir}: {e}"))?;
    }
    steps.end(BuilderStep::EnvReads);
    fs::remove_file(named).map_err(|e| format!("removing {}: {e}", named.display()))?;
    steps.end(BuilderStep::NamedLink);
    Ok(())
}

/// rustc's work directory for the output `out`, as the name rustc is given, in `names`
/// ([`Compile::names_dir`]), and the directory it names, made if it isn't there yet. a link left at
/// the name by an earlier run is replaced.
///
/// - a compile at `stage` `Full` with an incremental session works in [`RUSTC_WORK`] inside the
///   session, on the session's mount. rustc 1.99.0 and 1.100.0 hard-link each work product
///   between their work and the session (`link_or_copy`), 1.100.0 from the previous session too.
///   across two mounts every link fails and becomes a copy.
/// - one without a session works inside `out`, on the output's own mount, which the owned sandbox
///   binds from disk, so its files rename into place.
/// - one that stops at its metadata copies its one file and leaves the rest, so its work is
///   [`RUSTC_WORK`] in `cwd`, the run's working directory.
fn work_dirs(
    out: &Path,
    (cwd, names): (&Path, &Path),
    stage: Stage,
    incremental: Option<&str>,
) -> Result<(PathBuf, PathBuf), String> {
    let named = names.join(RUSTC_OUT);
    let work = match (stage, incremental) {
        (Stage::Full, Some(session)) => Path::new(session).join(RUSTC_WORK),
        (Stage::Full, None) => out.join(RUSTC_OUT),
        (Stage::Metadata, _) => cwd.join(RUSTC_WORK),
    };
    fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    match fs::remove_file(&named) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(format!("{}: {error}", named.display()));
        }
        _ => {}
    }
    std::os::unix::fs::symlink(&work, &named)
        .map_err(|e| format!("linking {}: {e}", named.display()))?;
    Ok((named, work))
}

/// what a compile reaches. that's its direct libraries and every library their nodes name, by the
/// path rustc is given each at with the input it shows. it's also every build script run whose
/// search paths it links with, in the order of their units' names.
#[derive(Debug, Default)]
struct Reached {
    libraries: BTreeMap<String, String>,
    searched: Vec<String>,
}

/// reads the nodes `compile` names and the nodes they name in turn, each once, since a library
/// below several of the compile's is named by each of their nodes. a named path given two
/// libraries, by the compile itself or by its nodes, is refused, since rustc would read whichever
/// came last. each name is in `names`, whatever directory a node gives it in.
fn reach(compile: &Compile, names: &Path) -> Result<Reached, String> {
    let names = names
        .to_str()
        .ok_or_else(|| format!("{} isn't UTF-8", names.display()))?;
    let mut libraries: BTreeMap<String, String> = BTreeMap::new();
    let mut searched: BTreeSet<&str> = BTreeSet::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut nodes = Vec::new();
    let mut waiting: Vec<String> = compile.nodes.clone();
    while let Some(path) = waiting.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let text =
            fs::read_to_string(&path).map_err(|e| format!("reading the node {path}: {e}"))?;
        let node = Node::parse(&text).map_err(|e| format!("{path}: {e}"))?;
        waiting.extend(node.nodes.iter().cloned());
        nodes.push(node);
    }
    let named = compile
        .libraries
        .iter()
        .chain(nodes.iter().flat_map(|node| &node.libraries));
    for (named, path) in named {
        let named = &named_in(names, named);
        match libraries.get(named) {
            None => {
                libraries.insert(named.clone(), path.clone());
            }
            Some(had) if had != path => {
                return Err(format!(
                    "two libraries are named {named}, {had} and {path}, by what this compile reads"
                ));
            }
            Some(_) => {}
        }
    }
    searched.extend(compile.link_search.iter().map(String::as_str));
    searched.extend(
        nodes
            .iter()
            .flat_map(|node| node.searched.iter().map(String::as_str)),
    );
    let mut searched: Vec<String> = searched.into_iter().map(str::to_owned).collect();
    // a run's store path starts with its hash. ordered by the unit's name after it, a run done
    // again keeps its place.
    searched.sort_by(|a, b| unit_name(a).cmp(unit_name(b)).then(a.cmp(b)));
    Ok(Reached {
        libraries,
        searched,
    })
}

/// the part of a store path's base name after its hash.
fn unit_name(path: &str) -> &str {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.split_once('-').map_or(base, |(_, name)| name)
}

/// removes what's left of a finished compile's work directory once its outputs are in place. that's
/// its dep-info, which names the build's own paths, a released `.rmeta` already copied out, and
/// every output copied rather than renamed. a directory there would be named rather than removed,
/// since the builder links nothing that removes a tree. a run that fails part way leaves its work
/// where it worked, in its output or in its session, where the engine removes it before seeding a
/// run.
fn remove_work(work: &Path) -> Result<(), String> {
    let entries = fs::read_dir(work).map_err(|e| format!("{}: {e}", work.display()))?;
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        fs::remove_file(&path).map_err(|e| format!("removing {}: {e}", path.display()))?;
    }
    fs::remove_dir(work).map_err(|e| format!("removing {}: {e}", work.display()))
}

/// the dep-info rustc wrote in `work`, which says which environment variables the compile read.
fn dep_info(work: &Path) -> Result<String, String> {
    let entries = fs::read_dir(work).map_err(|e| format!("{}: {e}", work.display()))?;
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|e| e == "d") {
            return fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()));
        }
    }
    Err(format!("rustc wrote no dep-info in {}", work.display()))
}

/// writes [`SOURCE_READS`] into the output, what rustc's dep-info says it read of the source the
/// link in `cwd` leads to. a compile without a source link, as on macOS, writes none, and the
/// backend then knows nothing of what it read.
fn write_reads(compile: &Compile, cwd: &Path, work: &Path, out: &Path) -> Result<(), String> {
    let Some(source) = &compile.source else {
        return Ok(());
    };
    let store = out.parent().ok_or("an output that isn't in a store")?;
    let reads = source_reads(
        &dep_info(work)?,
        &cwd.join(SOURCE),
        Path::new(source),
        store,
    );
    let file = out.join(SOURCE_READS);
    fs::write(&file, reads).map_err(|e| format!("{}: {e}", file.display()))
}

/// moves what rustc wrote in `work`, inside the output `out`, into place, once it has finished,
/// each rlib made canonical. what's copied rather than renamed stays in `work` until the work
/// goes. so a placing that copies every output, as from a session's work into an output on
/// another mount, leaves the work whole when it fails part way. `released` says the `.rmeta` is
/// in the output already. once released, it's read while this process may still be running, so
/// it's never written again.
fn move_outputs(work: &Path, out: &Path, released: bool) -> Result<(), String> {
    fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let entries = fs::read_dir(work).map_err(|e| format!("{}: {e}", work.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        // rustc's outputs are files. anything else, such as a temporary directory a stopped rustc
        // left, or a symlink, is refused rather than placed.
        if !entry.file_type().map_err(|e| e.to_string())?.is_file() {
            return Err(format!(
                "{} isn't a file rustc finished, so it isn't placed",
                path.display()
            ));
        }
        let extension = path.extension();
        // dep-info names the build's own paths and nothing reads it here.
        if extension.is_some_and(|e| e == "d")
            || (released && extension.is_some_and(|e| e == "rmeta"))
        {
            continue;
        }
        let name = path.file_name().expect("a directory entry has a name");
        let target = out.join(name);
        place_output(&path, &target).map_err(|e| format!("moving {}: {e}", path.display()))?;
        if extension.is_some_and(|e| e == "rlib") {
            canonicalize_file(&target).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    Ok(())
}

fn exit_code(status: std::process::ExitStatus) -> ExitCode {
    let code = status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1);
    ExitCode::from(u8::try_from(code).unwrap_or(1).max(1))
}

fn run_build_script(
    script: &RunBuildScript,
    out: &Path,
    program: &Path,
    args: &[OsString],
    steps: &mut Steps,
) -> Result<ExitCode, String> {
    let out_dir = out.join(OUT_DIR);
    fs::create_dir_all(&out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let mut command = Command::new(program);
    command.args(args).env("OUT_DIR", &out_dir);
    for (links, run) in &script.deps {
        for directive in recorded(Path::new(run))? {
            if let Directive::Metadata(key, value) = directive {
                command.env(format!("DEP_{}_{}", envify(links), envify(&key)), value);
            }
        }
    }
    if let Some(manifest) = std::env::var_os("CARGO_MANIFEST_DIR") {
        command.current_dir(manifest);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    jobserver(&mut command)?;
    let token = token(std::env::var_os("CARGO_MAKEFLAGS"))?;
    // the script is the tool this run starts, as rustc is a compile's. its own work, a C compile
    // among it, is what Cargo's run of it costs too. so its exec to its exit is the floor the
    // path holds the run to, and only the builder's work around it is Shikumi's.
    let started = monotonic_ns();
    let output = command
        .output()
        .map_err(|e| format!("running {}: {e}", program.display()))?;
    steps.ran = Some((started, monotonic_ns()));
    drop(token);
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        eprintln!("the build script failed; it printed:\n{stdout}");
        return Ok(exit_code(output.status));
    }
    let parsed = parse(&stdout).map_err(|e| e.to_string())?;
    for warning in &parsed.warnings {
        eprintln!("warning: {warning}");
    }
    if !parsed.errors.is_empty() {
        for error in &parsed.errors {
            eprintln!("error: {error}");
        }
        return Ok(ExitCode::FAILURE);
    }
    // a declared path inside the package's source, which a script often prints whole, is kept
    // relative to the package, so the record doesn't name the source's store path and a run
    // that depends only on its declared files doesn't refer to the rest of the source.
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from);
    let store = out.parent().ok_or("an output that isn't in a store")?;
    let directives: Vec<Directive> = parsed
        .directives
        .into_iter()
        .map(|directive| match (directive, &manifest) {
            (Directive::RerunIfChanged(path), Some(manifest)) => Directive::RerunIfChanged(
                relative_within(Path::new(&path), manifest, store).unwrap_or(path),
            ),
            (directive, _) => directive,
        })
        .collect();
    let path = out.to_str().ok_or("an output path that isn't UTF-8")?;
    let recorded = render(&directives).replace(path, OUT_TOKEN);
    fs::write(out.join(DIRECTIVES), recorded).map_err(|e| e.to_string())?;
    Ok(ExitCode::SUCCESS)
}

/// a token from the jobserver the owned sandbox names in `CARGO_MAKEFLAGS`, held while the tool
/// it was taken for runs and written back when it's dropped, as a make job takes one for each
/// child it starts. the engine starts the builder without one, so the slot's setup and the
/// builder's own work before and after the tool hold no core. under a daemon there's no such pool,
/// and the builder runs on the core its build was given, as [`jobserver`] says.
#[derive(Debug)]
struct Token {
    pool: fs::File,
    byte: u8,
}

impl Drop for Token {
    fn drop(&mut self) {
        // the pool has room for every token it handed out, so this doesn't wait. a write that
        // fails anyway costs the engine a core until the pool goes, as a killed builder's does.
        let _ = self.pool.write_all(&[self.byte]);
    }
}

/// under the owned sandbox each program the builder runs does so on a token it takes from the
/// engine's jobserver just before it starts and gives back once it exits. this waits for a token
/// from the pool `flags` names, `flags` being the value of `CARGO_MAKEFLAGS`. it reads GNU make's
/// `fifo:` form, the one the owned sandbox gives (`Jobserver::makeflags` in shikumi-engine), and
/// takes no token where `flags` names no such pool.
fn token(flags: Option<OsString>) -> Result<Option<Token>, String> {
    let Some(flags) = flags else {
        return Ok(None);
    };
    let Some(path) = flags
        .to_str()
        .and_then(|flags| {
            flags
                .split_ascii_whitespace()
                .find_map(|flag| flag.strip_prefix("--jobserver-auth=fifo:"))
        })
        .map(PathBuf::from)
    else {
        return Ok(None);
    };
    // read and write both, so opening never waits for the other end, which the engine holds.
    let mut pool = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| format!("opening the jobserver {}: {e}", path.display()))?;
    let mut byte = [0u8; 1];
    io::Read::read_exact(&mut pool, &mut byte)
        .map_err(|e| format!("taking a token from {}: {e}", path.display()))?;
    Ok(Some(Token {
        pool,
        byte: byte[0],
    }))
}

/// gives `command` a jobserver of its own unless it inherits one. it's a pipe holding a token for
/// each core `NIX_BUILD_CORES` grants beyond the one the process runs on. it's passed the way
/// Cargo passes its own (`Client::configure` in jobserver 0.1.34), which rustc 1.99.0 and
/// 1.100.0, both on that jobserver, and the `cc` crate read.
fn jobserver(command: &mut Command) -> Result<(), String> {
    if std::env::var_os("CARGO_MAKEFLAGS").is_some() {
        return Ok(());
    }
    let cores = std::env::var("NIX_BUILD_CORES")
        .ok()
        .and_then(|cores| cores.parse::<usize>().ok())
        .filter(|&cores| cores > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from));
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes two descriptors into the array, which is two ints long.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!(
            "making the jobserver: {}",
            io::Error::last_os_error()
        ));
    }
    let [read_end, write_end] = fds;
    let tokens = vec![b'|'; cores.saturating_sub(1)];
    let mut written = 0;
    while written < tokens.len() {
        // SAFETY: the buffer is valid for the length given, and write_end is the pipe just made.
        let wrote = unsafe {
            libc::write(
                write_end,
                tokens[written..].as_ptr().cast(),
                tokens.len() - written,
            )
        };
        if wrote < 0 {
            return Err(format!(
                "filling the jobserver: {}",
                io::Error::last_os_error()
            ));
        }
        written += wrote as usize;
    }
    command.env(
        "CARGO_MAKEFLAGS",
        format!(
            "-j --jobserver-fds={read_end},{write_end} --jobserver-auth={read_end},{write_end}"
        ),
    );
    let inherit = move || {
        for fd in [read_end, write_end] {
            // SAFETY: fcntl takes plain values. the parent opened fd and keeps it open until it
            // exits.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: as above.
            let set = unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) };
            if set < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    };
    // SAFETY: the hook runs in the child between fork and exec, and calls only fcntl, which is
    // async-signal-safe.
    unsafe { command.pre_exec(inherit) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// what [`moves_on_another_mount`] does when the test below runs it as a process of its own.
    const OTHER_MOUNT: &str = "SHIKUMI_BUILDER_OTHER_MOUNT";

    // the output can be a bind of a directory on another mount than the store directory's, as the
    // owned sandbox makes it, and a rename never crosses mounts. rustc's work without a session
    // goes inside the output, behind its fixed name, so the moves into place are renames. work on
    // another mount, as inside a session, is copied into place, and goes with the work. the mount
    // is a tmpfs, in a user and mount namespace this test's child gets before it execs this binary
    // again.
    #[test]
    fn rustc_s_work_moves_into_an_output_on_another_mount() {
        let directory = tempfile::tempdir().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "tests::moves_on_another_mount",
                "--ignored",
                "--nocapture",
            ])
            .env(OTHER_MOUNT, directory.path());
        shikumi_testing::in_namespace(&mut command, None);
        let output = command.output().unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            printed.contains("moved inside the output") && printed.contains("beside it: copied"),
            "{printed}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// mounts a tmpfs at an output's place, then moves a file into it from a work directory
    /// inside it and from one beside it, printing how each went.
    #[test]
    #[ignore = "run by rustc_s_work_moves_into_an_output_on_another_mount alone"]
    fn moves_on_another_mount() {
        let Some(directory) = std::env::var_os(OTHER_MOUNT) else {
            return;
        };
        let store = Path::new(&directory).join("store");
        let out = store.join("0000-out");
        fs::create_dir_all(&out).unwrap();
        let mounted = unsafe {
            // SAFETY: every string is NUL-terminated and lives across the call.
            libc::mount(
                c"tmpfs".as_ptr(),
                std::ffi::CString::new(out.as_os_str().as_encoded_bytes())
                    .unwrap()
                    .as_ptr(),
                c"tmpfs".as_ptr(),
                0,
                std::ptr::null(),
            )
        };
        assert_eq!(mounted, 0, "{}", io::Error::last_os_error());
        let (named, work) = work_dirs(
            &out,
            (&Path::new(&directory).join("build"), &store),
            Stage::Full,
            None,
        )
        .unwrap();
        fs::write(work.join("libx.rlib"), "!<arch>\n").unwrap();
        move_outputs(&named, &out, false).unwrap();
        remove_work(&work).unwrap();
        assert!(out.join("libx.rlib").exists());
        println!("moved inside the output");
        let beside = store.join(".rustc-out-beside");
        fs::create_dir_all(&beside).unwrap();
        fs::write(beside.join("liby.rlib"), "!<arch>\n").unwrap();
        // a copy leaves its source until the work goes, so a placing that fails part way leaves
        // the work whole for a run again to place.
        match move_outputs(&beside, &out, false) {
            Ok(()) if out.join("liby.rlib").exists() && beside.join("liby.rlib").exists() => {
                remove_work(&beside).unwrap();
                println!("beside it: copied");
            }
            other => println!("beside it: {other:?}"),
        }
    }

    // a released `.rmeta` is copied out of the output while rustc's process goes on, so the
    // output's copy stays as it was when the release was said. a final move that replaced it would
    // change it under a metadata unit copying it. what the moves leave of the work directory goes,
    // and the output holds only rustc's outputs.
    #[test]
    fn the_final_move_never_replaces_a_released_rmeta_and_leaves_no_work() {
        let directory = tempfile::tempdir().unwrap();
        let out = directory.path().join("out");
        let work = directory.path().join(RUSTC_OUT);
        fs::create_dir_all(&work).unwrap();
        // the release made the output, with its `.rmeta` in it.
        fs::create_dir_all(&out).unwrap();
        fs::write(work.join("libx.rmeta"), "written again").unwrap();
        fs::write(work.join("libx.rlib"), "!<arch>\n").unwrap();
        fs::write(work.join("x.d"), "deps").unwrap();
        fs::write(out.join("libx.rmeta"), "released").unwrap();
        move_outputs(&work, &out, true).unwrap();
        remove_work(&work).unwrap();
        assert_eq!(
            fs::read_to_string(out.join("libx.rmeta")).unwrap(),
            "released"
        );
        assert_eq!(
            fs::read_to_string(out.join("libx.rlib")).unwrap(),
            "!<arch>\n"
        );
        assert!(!out.join("x.d").exists());
        let mut left: Vec<String> = fs::read_dir(&out)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["libx.rlib", "libx.rmeta"]);
    }

    /// a stand-in for rustc that writes what a compile has written by the time its metadata is
    /// done, its metadata's temporary directory and some of its codegen among it, into its
    /// `--out-dir`, says the metadata is written, and works on until it's stopped.
    const CUT_SHORT_RUSTC: &str = r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
  if [ "$1" = --out-dir ]; then dir=$2; fi
  shift
done
echo deps > "$dir/x.d"
echo metadata > "$dir/libx.rmeta"
mkdir "$dir/rmetaAb12Cd" "$dir/rustcEf34Gh" "$dir/rustcEf34Gh/raw-dylibs"
echo stub > "$dir/rmetaAb12Cd/stub.rmeta"
echo stub > "$dir/rustcEf34Gh/raw-dylibs/x.so"
echo partial > "$dir/x.x.0-cgu.0.rcgu.o"
printf '{"$message_type":"artifact","artifact":"%s/libx.rmeta","emit":"metadata"}\n' "$dir" >&2
while :; do :; done
"#;

    // a compile that stops at its metadata stops rustc part way, with whatever it was writing
    // left in its work directory, temporaries rustc makes directories of among them. that
    // directory is in the run's working directory, which goes with the run, never in the output
    // or the store directory beside it, which is the slot's memory, so the output holds only the
    // metadata and nothing beside it is left.
    #[test]
    fn a_compile_stopped_at_its_metadata_leaves_only_the_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let rustc = directory.path().join("rustc");
        fs::write(&rustc, CUT_SHORT_RUSTC).unwrap();
        fs::set_permissions(&rustc, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let store = directory.path().join("store");
        let out = store.join("0000-out");
        fs::create_dir_all(&store).unwrap();
        let compile = Compile {
            stage: Stage::Metadata,
            ..reading(&[], &[], &[])
        };
        let build = directory.path().join("build");
        fs::create_dir_all(&build).unwrap();
        let code = super::compile(&compile, &out, &build, &rustc, &[], false).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        let listed = |dir: &Path| {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            listed(&store),
            ["0000-out"],
            "rustc's work was left beside the output"
        );
        assert_eq!(
            listed(&out),
            ["libx.rmeta"],
            "rustc's work was left in the output"
        );
    }

    /// a stand-in for rustc that counts its runs in `runs` beside it and writes a finished
    /// compile's work into its `--out-dir`, a dep-info and a 64 KiB binary saying which run wrote
    /// it.
    const COUNTING_RUSTC: &str = r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
  if [ "$1" = --out-dir ]; then dir=$2; fi
  shift
done
here=$(dirname "$0")
echo run >> "$here/runs"
run=$(wc -l < "$here/runs" | tr -d ' ')
echo "x: lib.rs" > "$dir/x.d"
{ echo "run $run"; head -c 65536 /dev/zero; } > "$dir/x"
"#;

    /// a session and a counting rustc in `directory`, and a full compile that keeps its session
    /// there.
    fn counted(directory: &Path) -> (Compile, PathBuf) {
        let rustc = directory.join("rustc");
        fs::write(&rustc, COUNTING_RUSTC).unwrap();
        fs::set_permissions(&rustc, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let session = directory.join("session");
        fs::create_dir_all(&session).unwrap();
        let compile = Compile {
            incremental: Some(session.to_string_lossy().into_owned()),
            ..reading(&[], &[], &[])
        };
        (compile, rustc)
    }

    /// how many times the counting rustc in `directory` ran.
    fn runs(directory: &Path) -> usize {
        fs::read_to_string(directory.join("runs"))
            .map(|runs| runs.lines().count())
            .unwrap_or(0)
    }

    /// the run that wrote the binary in `out`, as the counting rustc says it.
    fn written_by(out: &Path) -> String {
        let binary = fs::read(out.join("x")).unwrap();
        let line = binary.iter().position(|&b| b == b'\n').unwrap();
        String::from_utf8_lossy(&binary[..line]).into_owned()
    }

    // a compile whose placing failed after its rustc finished, as one whose builder was killed
    // there, leaves rustc's work in its session. the next build's compile isn't told to place it,
    // so it runs rustc and gives what this run's rustc wrote, never the work it found.
    #[test]
    fn work_left_in_a_session_is_compiled_again_unless_the_run_is_told_to_place_it() {
        let directory = tempfile::tempdir().unwrap();
        let (compile, rustc) = counted(directory.path());
        let store = directory.path().join("store");
        let out = store.join("0000-out");
        fs::create_dir_all(&out).unwrap();
        fs::set_permissions(&out, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();
        let build = directory.path().join("build");
        fs::create_dir_all(&build).unwrap();
        let placing = super::compile(&compile, &out, &build, &rustc, &[], false);
        assert!(placing.is_err(), "a compile placed into a read-only output");
        fs::set_permissions(&out, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let code = super::compile(&compile, &out, &build, &rustc, &[], false).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(runs(directory.path()), 2, "the second compile ran no rustc");
        assert_eq!(written_by(&out), "run 2");
    }

    // rustc's outputs are files. a directory in its work, as a stopped rustc's temporary one, is
    // refused by name rather than placed.
    #[test]
    fn a_directory_in_rustc_s_work_is_refused_by_name() {
        let directory = tempfile::tempdir().unwrap();
        let (work, out) = (directory.path().join("work"), directory.path().join("out"));
        fs::create_dir_all(work.join("rustcAb12Cd")).unwrap();
        fs::write(work.join("x"), "x").unwrap();
        let placed = move_outputs(&work, &out, false);
        assert!(
            placed
                .as_ref()
                .is_err_and(|error| error.contains("rustcAb12Cd")),
            "{placed:?}"
        );
        assert!(!out.join("rustcAb12Cd").exists());
    }

    /// what [`places_what_rustc_finished`] does when the test below runs it as a process of its
    /// own.
    const PLACING: &str = "SHIKUMI_BUILDER_PLACING";

    // a compile whose rustc finished and whose placing then failed for want of room, as in an
    // output in a full memory filesystem, runs again told to place. it places what that rustc
    // wrote into an output with room, and starts no rustc. the room is a tmpfs too small for the
    // binary, mounted in a user and mount namespace this test's child gets before it execs this
    // binary again. the second compile is told to place, as `main` tells it from the engine's
    // variable.
    #[test]
    fn a_compile_told_to_place_places_what_its_first_run_s_rustc_finished() {
        let directory = tempfile::tempdir().unwrap();
        let mut command = shikumi_testing::rerun("tests::places_what_rustc_finished");
        command.env(PLACING, directory.path());
        shikumi_testing::in_namespace(&mut command, None);
        let output = command.output().unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            printed.contains("placed: run 1, rustc ran 1"),
            "{printed}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// compiles into an output on a tmpfs too small for its binary, then into one with room, told
    /// to place, printing what was placed and how often rustc ran.
    #[test]
    #[ignore = "run by a_compile_told_to_place_places_what_its_first_run_s_rustc_finished alone"]
    fn places_what_rustc_finished() {
        let Some(directory) = std::env::var_os(PLACING) else {
            return;
        };
        let directory = Path::new(&directory);
        let (compile, rustc) = counted(directory);
        let store = directory.join("store");
        let full = store.join("0000-out");
        fs::create_dir_all(&full).unwrap();
        shikumi_testing::mount_memory(&full, 16 << 10).unwrap();
        let build = directory.join("build");
        fs::create_dir_all(&build).unwrap();
        let placing = super::compile(&compile, &full, &build, &rustc, &[], false);
        assert!(
            placing
                .as_ref()
                .is_err_and(|error| error.contains("No space left on device")),
            "{placing:?}"
        );
        let out = store.join("0001-out");
        let code = super::compile(&compile, &out, &build, &rustc, &[], true).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        println!(
            "placed: {}, rustc ran {}",
            written_by(&out),
            runs(directory)
        );
    }

    /// a compile of a binary reading `libraries` directly, with `nodes`, as `reach` takes it.
    fn reading(libraries: &[(&str, &str)], nodes: &[&Path], link_search: &[&str]) -> Compile {
        Compile {
            stage: Stage::Full,
            kind: Kind::Bin,
            target: "x".to_owned(),
            work: "/build".to_owned(),
            build_script: None,
            link_search: link_search.iter().map(|&path| path.to_owned()).collect(),
            source: None,
            incremental: None,
            libraries: libraries
                .iter()
                .map(|&(named, path)| (named.to_owned(), path.to_owned()))
                .collect(),
            nodes: nodes
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
            rpath: None,
        }
    }

    /// writes `node` at `name` in `dir`, as the engine writes one.
    fn node_file(dir: &Path, name: &str, node: &Node) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, node.render().unwrap()).unwrap();
        path
    }

    fn library(named: &str, path: &str) -> (String, String) {
        (named.to_owned(), path.to_owned())
    }

    // a library two nodes name, as in a diamond, is reached once. a node a node names is read in
    // turn, so a library three levels down is reached. the runs a link searches come in the
    // order of their units' names, whatever their hashes and wherever they were named.
    #[test]
    fn a_compile_reaches_every_library_below_it_through_the_nodes() {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let bottom = node_file(
            dir,
            "bottom-node",
            &Node {
                libraries: vec![library("/s/.shikumi-deep", "/s/d-deep")],
                searched: vec!["/s/a-zeta-run".to_owned()],
                nodes: Vec::new(),
            },
        );
        let side = Node {
            libraries: vec![library("/s/.shikumi-shared", "/s/c-shared")],
            searched: Vec::new(),
            nodes: vec![bottom.to_string_lossy().into_owned()],
        };
        let left = node_file(dir, "left-node", &side);
        let right = node_file(dir, "right-node", &side);
        let compile = reading(
            &[
                ("/s/.shikumi-left", "/s/l-left"),
                ("/s/.shikumi-right", "/s/r-right"),
            ],
            &[&left, &right],
            &["/s/z-alpha-run"],
        );
        let reached = reach(&compile, Path::new("/s")).unwrap();
        assert_eq!(
            reached.libraries,
            BTreeMap::from([
                library("/s/.shikumi-deep", "/s/d-deep"),
                library("/s/.shikumi-left", "/s/l-left"),
                library("/s/.shikumi-right", "/s/r-right"),
                library("/s/.shikumi-shared", "/s/c-shared"),
            ])
        );
        assert_eq!(reached.searched, ["/s/z-alpha-run", "/s/a-zeta-run"]);
    }

    // two nodes that give one named path different libraries are a plan that disagrees with
    // itself. it's refused, naming both, rather than rustc given whichever was read last.
    #[test]
    fn two_libraries_at_one_named_path_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let other = node_file(
            directory.path(),
            "other-node",
            &Node {
                libraries: vec![library("/s/.shikumi-lib", "/s/b-lib")],
                ..Node::default()
            },
        );
        let compile = reading(&[("/s/.shikumi-lib", "/s/a-lib")], &[&other], &[]);
        let refused =
            reach(&compile, Path::new("/s")).expect_err("two libraries at one path were taken");
        assert!(
            refused.contains("/s/a-lib") && refused.contains("/s/b-lib"),
            "{refused}"
        );
    }

    // the compile's own libraries at one named path are refused as surely as two its nodes give.
    #[test]
    fn two_of_the_compile_s_own_libraries_at_one_named_path_are_refused() {
        let compile = reading(
            &[
                ("/s/.shikumi-lib", "/s/a-lib"),
                ("/s/.shikumi-lib", "/s/b-lib"),
            ],
            &[],
            &[],
        );
        let refused =
            reach(&compile, Path::new("/s")).expect_err("two libraries at one path were taken");
        assert!(
            refused.contains("/s/a-lib") && refused.contains("/s/b-lib"),
            "{refused}"
        );
    }

    // a node the compile names that isn't there is a failure naming it.
    #[test]
    fn a_missing_node_is_named() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("gone-node");
        let refused = reach(&reading(&[], &[&missing], &[]), Path::new("/s"))
            .expect_err("read a missing node");
        assert!(refused.contains("gone-node"), "{refused}");
    }

    // under the owned sandbox's pool the builder waits for a token while every one is out, takes
    // one once it's back, and writes it back when it's done with it. any other jobserver, or none,
    // costs it no token.
    #[test]
    fn a_tool_s_token_comes_from_the_pool_and_goes_back() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("jobs");
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: mkfifo reads the null-terminated path, which lives for the call.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        // the engine's end, holding the pool open both ways, as the engine does.
        let mut engine = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let flags = OsString::from(format!("-j --jobserver-auth=fifo:{}", path.display()));
        let (took, taken) = std::sync::mpsc::channel();
        let taker = std::thread::spawn(move || {
            let token = token(Some(flags))
                .unwrap()
                .expect("the pool's flags give a token");
            took.send(()).unwrap();
            drop(token);
        });
        assert!(
            taken
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "a token came out of an empty pool"
        );
        engine.write_all(b"+").unwrap();
        taken
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the token put in the pool never came out");
        taker.join().unwrap();
        let mut back = [0u8; 1];
        io::Read::read_exact(&mut engine, &mut back).unwrap();
        assert_eq!(&back, b"+", "the token wasn't given back as it was taken");
        assert!(token(None).unwrap().is_none());
        let fds = OsString::from("-j --jobserver-fds=3,4 --jobserver-auth=3,4");
        assert!(token(Some(fds)).unwrap().is_none());
    }

    // a build script's run tells when the script ran, from its exec to its exit, on the line a
    // compile tells rustc's on, so the path can tell the script's own work from the builder's.
    #[test]
    fn a_build_script_s_run_tells_when_the_script_ran() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("build_script_build");
        fs::write(
            &script,
            "#!/bin/sh\nsleep 0.05\necho cargo:rustc-cfg=planted\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let out = directory.path().join("store").join("0000-run");
        fs::create_dir_all(&out).unwrap();
        let mut steps = Steps::default();
        let before = monotonic_ns();
        let code = run_build_script(
            &RunBuildScript { deps: Vec::new() },
            &out,
            &script,
            &[],
            &mut steps,
        )
        .unwrap();
        let after = monotonic_ns();
        assert_eq!(code, ExitCode::SUCCESS);
        let line = steps.line().expect("the script's run told no tool line");
        let read = shikumi_rust_builder::tool_ran(line.trim_end()).expect("the line reads back");
        assert!(
            before <= read.start_ns
                && read.start_ns + 50_000_000 <= read.end_ns
                && read.end_ns <= after,
            "the script ran {}..{}, outside {before}..{after} or shorter than its sleep",
            read.start_ns,
            read.end_ns
        );
        // the line is told here rather than on drop, so the test's own stderr stays as it was.
        steps.ran = None;
    }
}
