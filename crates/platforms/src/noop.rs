//! `shikumi-platform noop`: the no-op guards on a real install, run as the user the checks run
//! as.

use std::path::{Path, PathBuf};

use shikumi_cache::CacheDir;
use shikumi_transport::LocalRoots;

#[derive(Debug, clap::Args)]
pub(crate) struct NoOpArgs {
    #[arg(long)]
    pub(crate) shikumi: PathBuf,
    #[arg(long)]
    pub(crate) bench: PathBuf,
    /// the toolchain's cargo, which writes the fixture's lock.
    #[arg(long)]
    pub(crate) cargo: PathBuf,
    /// a directory of the user's own, where the fixture is generated, built and moved.
    #[arg(long)]
    pub(crate) work: PathBuf,
    /// where each build's trace, output and stderr go.
    #[arg(long)]
    pub(crate) out: PathBuf,
    /// leaves the output in place before the build that has to find it deleted: the planted
    /// fault.
    #[arg(long)]
    pub(crate) keep_output: bool,
}

/// the default fixture built once, then again as a no-op that has to take its guards and open no
/// connection, then moved and with an output deleted, each of which has to take the full path,
/// with the moved worktree's root registered again. it fails naming the first expectation that
/// didn't hold, since each build after the first means something only once the one before held.
pub(crate) fn run(args: &NoOpArgs) -> Result<String, String> {
    let fresh = args.work.join("ws");
    std::fs::create_dir_all(&args.work).map_err(|error| error.to_string())?;
    command(
        shikumi_descriptors::command(&args.bench)
            .args(["generate", "rust-workspace", "--seed", "1", "--out"])
            .arg(&fresh),
        "generating the fixture",
    )?;
    // a build plans `--locked`, and nothing in the fixture comes from a registry, so Cargo writes
    // its lock offline, as the bench does for its own.
    command(
        shikumi_descriptors::command(&args.cargo)
            .args(["generate-lockfile", "--offline"])
            .current_dir(&fresh),
        "writing the fixture's lock",
    )?;
    for git in [
        &["init", "-q"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=shikumi",
            "-c",
            "user.email=shikumi@localhost",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        command(
            shikumi_descriptors::command("git")
                .args(git)
                .current_dir(&fresh),
            "committing the fixture",
        )?;
    }
    let first = build(args, &fresh, "first")?;
    let handed = first.handed;
    expect(
        build(args, &fresh, "no-op")?.connections == 0,
        "the no-op after the first build opened a connection",
    )?;
    let moved = args.work.join("ws-moved");
    std::fs::rename(&fresh, &moved).map_err(|error| format!("moving the worktree: {error}"))?;
    expect(
        build(args, &moved, "moved")?.connections > 0,
        "the build of the moved worktree took the guards",
    )?;
    let directory = LocalRoots::indirect_roots();
    let registrations = registrations(&directory);
    std::fs::write(args.out.join("registrations.txt"), registrations.join("\n"))
        .map_err(|error| format!("writing the registrations: {error}"))?;
    expect(
        registrations
            .iter()
            .any(|line| line.contains(&format!(" -> {}/", moved.display()))),
        &format!(
            "the moved worktree's root wasn't registered again: {} registrations under {} name no link under {}",
            registrations.len(),
            directory.display(),
            moved.display()
        ),
    )?;
    expect(
        build(args, &moved, "moved-no-op")?.connections == 0,
        "the no-op after the moved worktree's build opened a connection",
    )?;
    let Some(deleted) = delete_one(&handed, args.keep_output)? else {
        return Ok("the build ran every unit as a derivation, so its outputs are in the store, where no user deletes one; the deleted output wasn't tried".to_owned());
    };
    expect(
        build(args, &moved, "deleted")?.connections > 0,
        &format!(
            "the build after {} was deleted took the guards",
            deleted.display()
        ),
    )?;
    expect(
        build(args, &moved, "deleted-no-op")?.connections == 0,
        "the no-op after the deleted output's build opened a connection",
    )?;
    Ok("every expectation held".to_owned())
}

fn expect(held: bool, otherwise: &str) -> Result<(), String> {
    if held {
        Ok(())
    } else {
        Err(otherwise.to_owned())
    }
}

fn command(command: &mut std::process::Command, what: &str) -> Result<(), String> {
    crate::process::output(command, what).map(drop)
}

struct Built {
    connections: usize,
    /// the outputs the build handed to the cache, by the store paths they're addressed with.
    handed: Vec<String>,
}

/// `shikumi build` of the worktree at `root`, its trace, output and stderr kept as `<name>.*`.
fn build(args: &NoOpArgs, root: &Path, name: &str) -> Result<Built, String> {
    let trace = args.out.join(format!("{name}.trace.json"));
    let file = |kind: &str| {
        std::fs::File::create(args.out.join(format!("{name}.{kind}")))
            .map_err(|error| format!("{name}.{kind}: {error}"))
    };
    command(
        shikumi_descriptors::command(&args.shikumi)
            .arg("build")
            .arg("--manifest-path")
            .arg(root.join("Cargo.toml"))
            .arg("--trace")
            .arg(&trace)
            .current_dir(root)
            .stdout(file("stdout")?)
            .stderr(file("stderr")?),
        &format!("the {name} build"),
    )?;
    // a build in the owned sandbox leaves its generation to the worktree's ingest owner, so the
    // next build finds it only once the owner is done.
    command(
        shikumi_descriptors::command(&args.shikumi)
            .arg("ingest")
            .arg("--worktree")
            .arg(root)
            .arg("--wait")
            .stdout(file("ingest.stdout")?)
            .stderr(file("ingest.stderr")?),
        &format!("waiting for the {name} build's ingest"),
    )?;
    let text =
        std::fs::read_to_string(&trace).map_err(|error| format!("{}: {error}", trace.display()))?;
    let lines =
        shikumi_trace::read(&text).map_err(|error| format!("{}: {error}", trace.display()))?;
    let line = lines
        .into_iter()
        .find_map(|line| match line {
            shikumi_trace::Line::Build(build) => Some(build),
            _ => None,
        })
        .ok_or_else(|| format!("{} has no build line", trace.display()))?;
    Ok(Built {
        connections: line.daemon.map_or(0, |daemon| daemon.connections.len()),
        handed: line
            .handed
            .map(|handed| handed.paths().to_vec())
            .unwrap_or_default(),
    })
}

/// each registration of an indirect root in `directory` as `<entry> -> <link>`, or the one line
/// saying why the directory couldn't be read.
fn registrations(directory: &Path) -> Vec<String> {
    match std::fs::read_dir(directory) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| match std::fs::read_link(entry.path()) {
                Ok(link) => format!("{} -> {}", entry.path().display(), link.display()),
                Err(error) => format!("{}: {error}", entry.path().display()),
            })
            .collect(),
        Err(error) => vec![format!("{}: {error}", directory.display())],
    }
}

/// deletes the first handed output's stable name in the user's cache, or with `keep` only finds
/// it. none when the build handed nothing over.
fn delete_one(handed: &[String], keep: bool) -> Result<Option<PathBuf>, String> {
    let Some(first) = handed.first() else {
        return Ok(None);
    };
    let path = shikumi_derivation::StoreDir::default()
        .parse(first)
        .map_err(|error| format!("{first}: {error}"))?;
    let cache = CacheDir::for_user().map_err(|error| format!("the user's cache: {error}"))?;
    let named = cache.named(&path);
    if std::fs::symlink_metadata(&named).is_err() {
        return Err(format!("{first} has no stable name at {}", named.display()));
    }
    if !keep {
        shikumi_tree::remove_tree(&named)
            .map_err(|error| format!("deleting {}: {error}", named.display()))?;
    }
    Ok(Some(named))
}
