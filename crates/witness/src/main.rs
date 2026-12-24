//! `shikumi-witness [--sorted SOURCE]... PROGRAM [ARGUMENT...]`: looks at what this build can see
//! of its sandbox, shows each `SOURCE` as its sorted copy, and prints one line that says both. then
//! it becomes `PROGRAM`, with its arguments, environment and standard streams as they came.

use std::ffi::OsString;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use shikumi_witness::copy::Room;
use shikumi_witness::{
    AsFound, Found, Listing, SORTED, Sight, added, judged_directories, line, show,
};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let mut sources = Vec::new();
    let program = loop {
        match args.next() {
            Some(word) if word == SORTED => sources.extend(args.next().map(PathBuf::from)),
            Some(program) => break program,
            None => {
                eprintln!("shikumi-witness: no program was named to run");
                return ExitCode::FAILURE;
            }
        }
    };
    let read = |path: &str| std::fs::read(path).ok().map(|text| lossy(&text));
    let working_directory = std::env::current_dir().ok();
    let (users, interfaces, mounts) = (
        read("/proc/self/uid_map"),
        read("/proc/net/dev"),
        read("/proc/self/mountinfo"),
    );
    let store = std::env::var("NIX_STORE").unwrap_or_else(|_| "/nix/store".to_owned());
    let sight = Sight {
        working_directory: working_directory.as_deref().and_then(|at| at.to_str()),
        process: std::process::id(),
        users: users.as_deref(),
        interfaces: interfaces.as_deref(),
        mounts: mounts.as_deref(),
        store: &store,
    };
    // in one write, so nothing of the unit's can come before its end. a build whose log takes no
    // write has said nothing, which vouches for nothing, and the unit's own output still counts.
    // the view is judged before anything is mounted, so no mount made here counts against it.
    let mut differences = sight.differences();
    if differences.is_empty() {
        differences = added(&store, &listings(&store));
    }
    let as_found = match shown_sorted(&sources) {
        Ok(as_found) => as_found,
        Err(error) => {
            eprintln!("shikumi-witness: making a namespace for the sources' copies: {error}");
            return ExitCode::FAILURE;
        }
    };
    let _ = std::io::stderr().write_all(line(&differences, &as_found).as_bytes());
    let error = become_program(&program, args);
    eprintln!("shikumi-witness: running {}: {error}", program.display());
    ExitCode::FAILURE
}

/// the names in each directory whose names are judged. one that isn't there has none.
fn listings(store: &str) -> Vec<Listing> {
    let names = |at: &str| match std::fs::read_dir(at) {
        Ok(entries) => entries
            .map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into_owned()))
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
    };
    judged_directories(store)
        .into_iter()
        .map(|at| {
            let names = names(&at);
            (at, names)
        })
        .collect()
}

/// shows each of `sources` as its sorted copy, and gives those it couldn't, each with why. an error
/// leaves this process where no unit may run.
fn shown_sorted(sources: &[PathBuf]) -> std::io::Result<Vec<Found>> {
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let owned = show::own_namespace()?;
    let mut room = Room::of_a_unit();
    let mut shown = |source: &PathBuf| match owned {
        true => show::sorted(source, &mut room),
        false => Err(AsFound::Refused),
    };
    Ok(sources
        .iter()
        .filter_map(|source| Some((source.display().to_string(), shown(source).err()?)))
        .collect())
}

fn lossy(text: &[u8]) -> String {
    String::from_utf8_lossy(text).into_owned()
}

/// runs `program` in this process's place, under the name a daemon would have started it by, its
/// file's. it returns only where it couldn't.
#[cfg(unix)]
fn become_program(program: &OsString, args: impl Iterator<Item = OsString>) -> std::io::Error {
    use std::os::unix::process::CommandExt as _;

    let name = std::path::Path::new(program)
        .file_name()
        .unwrap_or(program.as_os_str())
        .to_owned();
    std::process::Command::new(program)
        .arg0(name)
        .args(args)
        .exec()
}

#[cfg(not(unix))]
fn become_program(_: &OsString, _: impl Iterator<Item = OsString>) -> std::io::Error {
    std::io::ErrorKind::Unsupported.into()
}
