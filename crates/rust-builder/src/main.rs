//! `shikumi-rust-builder`, the program every Rust unit's action runs, under the owned sandbox or a
//! daemon's alike, with the unit's output at `$out` and `/build` as its working directory.
//!
//! - `compile` runs rustc into a directory of its own and copies what it wrote into the output.
//!   with `--stage metadata` it stops rustc once the `.rmeta` is written, which is how a
//!   derivation gives a crate's metadata on stable rustc: the same command as the full compile, so
//!   the same crate hash, cut short. with `--stage full` it lets rustc finish, and says
//!   [`shikumi_rust_builder::RELEASED`] once the `.rmeta` is in the output, which is when the owned
//!   sandbox hands a fused pair's metadata unit its output. every rlib it copies is canonical
//!   ([`shikumi_rust_builder::canonicalize`]). with `--source` it reads the package's source
//!   through a link at a fixed path and records, beside the `.rmeta`, what rustc read of it
//!   ([`shikumi_rust_builder::SOURCE_READS`]), and with `--incremental` it leaves rustc's session
//!   where the engine can keep it ([`shikumi_rust_builder::keep_newest`]).
//! - `run-build-script` runs a compiled build script with `OUT_DIR` inside the output and records
//!   the directives it printed.

use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use shikumi_rust_builder::Command as Builder;

use shikumi_rust_builder::{
    AS_RUSTC, Compile, DIRECTIVES, Directive, Kind, LinkTarget, OUT_DIR, OUT_TOKEN, RELEASED,
    RunBuildScript, SEPARATOR, SOURCE, SOURCE_READS, Stage, canonicalize_file, compile_env, envify,
    keep_newest, last_string, parse, recorded, relative_within, render, source_reads,
};

/// where rustc writes, under the working directory, before the builder copies its output.
const RUSTC_OUT: &str = "rustc-out";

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
    // standing in for rustc for a planning cargo: see [`AS_RUSTC`].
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
        Builder::Compile(compile) => self::compile(&compile, &path, &program_args),
        Builder::RunBuildScript(script) => run_build_script(&script, &path, &program_args),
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

fn compile(compile: &Compile, program: &Path, args: &[OsString]) -> Result<ExitCode, String> {
    let out = output_dir()?;
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let work = cwd.join(RUSTC_OUT);
    fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    if let Some(source) = &compile.source {
        let link = cwd.join(SOURCE);
        std::os::unix::fs::symlink(source, &link)
            .map_err(|e| format!("linking {}: {e}", link.display()))?;
    }
    let mut command = Command::new(program);
    command.args(args);
    if let Some(dir) = &compile.incremental {
        // a seed's reads are what the run it came from read; this run's are written only once it
        // finishes, so one stopped part way leaves none and nothing keeps its session.
        match fs::remove_file(Path::new(dir).join(shikumi_rust_builder::READS)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(format!("{dir}: {error}"));
            }
            _ => {}
        }
        command.arg(format!("-Cincremental={dir}"));
    }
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
                    command.arg("-l").arg(value);
                }
                Directive::LinkSearch(value) => {
                    command.arg("-L").arg(value);
                }
                Directive::LinkArg(target, value) => {
                    if applies(compile, &target) {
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
    for run in &compile.link_search {
        for directive in recorded(Path::new(run))? {
            if let Directive::LinkSearch(value) = directive {
                command.arg("-L").arg(value);
            }
        }
    }
    command
        .arg("--out-dir")
        .arg(&work)
        .stdin(Stdio::null())
        .stderr(Stdio::piped());
    jobserver(&mut command)?;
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
            let artifact = PathBuf::from(
                last_string(&line, "artifact").ok_or("an artifact notice without its path")?,
            );
            let name = artifact
                .file_name()
                .ok_or("an artifact notice naming no file")?;
            fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
            fs::copy(&artifact, out.join(name))
                .map_err(|e| format!("copying {}: {e}", artifact.display()))?;
            // rustc wrote its dep-info, whole, before it began the metadata.
            write_reads(compile, &cwd, &work, &out)?;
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
        } else if let Some(rendered) = last_string(&line, "rendered") {
            eprint!("{rendered}");
        }
    }
    let status = child
        .wait()
        .map_err(|e| format!("waiting for rustc: {e}"))?;
    if compile.stage == Stage::Metadata {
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
    copy_outputs(&work, &out, released)?;
    if !released {
        write_reads(compile, &cwd, &work, &out)?;
    }
    if let Some(dir) = &compile.incremental {
        keep_newest(Path::new(dir), &dep_info(&work)?)
            .map_err(|e| format!("keeping the session in {dir}: {e}"))?;
    }
    Ok(ExitCode::SUCCESS)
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

/// writes [`SOURCE_READS`] into the output: what rustc's dep-info says it read of the source the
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

/// copies what rustc wrote in `work` into the output `out`, once it has finished, each rlib made
/// canonical. `released` says the `.rmeta` is in the output already: once released, it's read
/// while this process may still be running, so it's never written again.
fn copy_outputs(work: &Path, out: &Path, released: bool) -> Result<(), String> {
    fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let entries = fs::read_dir(work).map_err(|e| format!("{}: {e}", work.display()))?;
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        let extension = path.extension();
        // dep-info names the build's own paths and nothing reads it here.
        if extension.is_some_and(|e| e == "d")
            || (released && extension.is_some_and(|e| e == "rmeta"))
        {
            continue;
        }
        let name = path.file_name().expect("a directory entry has a name");
        let target = out.join(name);
        fs::copy(&path, &target).map_err(|e| format!("copying {}: {e}", path.display()))?;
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
    program: &Path,
    args: &[OsString],
) -> Result<ExitCode, String> {
    let out = output_dir()?;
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
    let output = command
        .output()
        .map_err(|e| format!("running {}: {e}", program.display()))?;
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

/// gives `command` a jobserver of its own unless it inherits one: a pipe holding a token for each
/// core `NIX_BUILD_CORES` grants beyond the one the process runs on, passed the way Cargo passes
/// its own (`Client::configure` in jobserver 0.1.34), which rustc 1.99.0 and the `cc` crate read.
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
            // SAFETY: fcntl takes plain values; the parent opened fd and keeps it open until it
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

    // a released `.rmeta` is copied out of the output while rustc's process goes on, so the
    // output's copy stays as it was when the release was said. a final copy that wrote over it
    // truncates it first, and a metadata unit copying it then takes a truncated file, as a
    // private workspace's build did with a small crate whose codegen finished during the copy.
    #[test]
    fn the_final_copy_never_writes_over_a_released_rmeta() {
        let directory = tempfile::tempdir().unwrap();
        let (work, out) = (directory.path().join("work"), directory.path().join("out"));
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&out).unwrap();
        fs::write(work.join("libx.rmeta"), "written again").unwrap();
        fs::write(work.join("libx.rlib"), "!<arch>\n").unwrap();
        fs::write(work.join("x.d"), "deps").unwrap();
        fs::write(out.join("libx.rmeta"), "released").unwrap();
        copy_outputs(&work, &out, true).unwrap();
        assert_eq!(
            fs::read_to_string(out.join("libx.rmeta")).unwrap(),
            "released"
        );
        assert_eq!(
            fs::read_to_string(out.join("libx.rlib")).unwrap(),
            "!<arch>\n"
        );
        assert!(!out.join("x.d").exists());
    }
}
