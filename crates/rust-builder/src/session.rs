//! a compile's incremental session as a warm directory the engine can keep and seed from: once
//! rustc has finished, only each crate's newest finished session is left, with its lock file, and
//! the environment variables the compile read are recorded beside it.
//!
//! rustc 1.99.0 keeps a crate's sessions in `<dir>/<crate>-<id>/`, each `s-<time>-<random>-<hash>`
//! once finished and `s-<time>-<random>-working` while running, with a lock file
//! `s-<time>-<random>.lock` beside each (`rustc_incremental/src/persist/fs.rs`). a later run seeds
//! from the newest finished one, and deletes any session whose lock file is missing, so a session
//! is kept with its lock.

use std::fs;
use std::io;
use std::path::Path;

/// the file, at the top of the incremental directory, that holds the compile's environment reads,
/// one per line, as rustc's dep-info writes them after `# env-dep:`: `NAME=value` with `\`, newline
/// and carriage return escaped, or `NAME` alone for a variable that wasn't set.
pub const READS: &str = "env-reads";

const ENV_DEP: &str = "# env-dep:";

/// the environment reads in a dep-info file's text, sorted, as [`READS`] holds them.
pub fn env_reads(dep_info: &str) -> String {
    let mut reads: Vec<&str> = dep_info
        .lines()
        .filter_map(|line| line.strip_prefix(ENV_DEP))
        .collect();
    reads.sort_unstable();
    reads.dedup();
    let mut out = String::new();
    for read in reads {
        out.push_str(read);
        out.push('\n');
    }
    out
}

/// the first variable a session that recorded `reads` read with another value than a compile whose
/// environment is `env` gives it, or set where it was unset; none when the session suits.
pub fn unsuited<'a, 'r>(reads: &'r str, env: impl Fn(&str) -> Option<&'a str>) -> Option<&'r str> {
    reads.lines().find_map(|read| {
        let (name, matches) = match read.split_once('=') {
            Some((name, value)) => (name, env(name).is_some_and(|now| escape(now) == value)),
            None => (read, env(read).is_none()),
        };
        (!matches).then_some(name)
    })
}

/// a value as rustc writes it in dep-info (`escape_dep_env`, rustc 1.99.0
/// `rustc_interface/src/passes.rs`).
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out
}

/// leaves only each crate's newest finished session in `dir`, with its lock file, and writes the
/// compile's environment reads beside them.
pub fn keep_newest(dir: &Path, dep_info: &str) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            prune_crate(&entry.path())?;
        }
    }
    fs::write(dir.join(READS), env_reads(dep_info))
}

/// a session's name split into its stem, `s-<time>-<random>`, its time, which rustc writes in
/// base 36, and whether it finished.
fn session(name: &str) -> Option<(&str, u128, bool)> {
    let rest = name.strip_prefix("s-")?;
    let mut parts = rest.splitn(3, '-');
    let (time, random, tail) = (parts.next()?, parts.next()?, parts.next()?);
    let stem = &name[..2 + time.len() + 1 + random.len()];
    Some((
        stem,
        u128::from_str_radix(time, 36).ok()?,
        tail != "working",
    ))
}

fn prune_crate(dir: &Path) -> io::Result<()> {
    let names: Vec<String> = fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<_>>()?;
    let newest = names
        .iter()
        .filter_map(|name| session(name).filter(|(_, _, finished)| *finished))
        .max_by_key(|(stem, time, _)| (*time, *stem))
        .map(|(stem, _, _)| stem.to_owned());
    for name in &names {
        let stem = match name.strip_suffix(".lock") {
            Some(stem) => Some(stem),
            None => session(name).map(|(stem, _, _)| stem),
        };
        if stem.is_some() && stem == newest.as_deref() {
            continue;
        }
        let path = dir.join(name);
        if fs::symlink_metadata(&path)?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // what rustc 1.99.0 wrote for `env!("SHK_A")` set to `x\y`, newline, `z=w`, `env!("SHK_C")`
    // set empty, and `option_env!("SHK_UNSET")`.
    const DEP_INFO: &str = "lib.d: lib.rs\n\nlib.rs:\n\n# env-dep:SHK_A=x\\\\y\\nz=w\n# env-dep:SHK_C=\n# env-dep:SHK_UNSET\n";

    #[test]
    fn a_session_suits_only_the_environment_it_read() {
        let reads = env_reads(DEP_INFO);
        assert_eq!(reads, "SHK_A=x\\\\y\\nz=w\nSHK_C=\nSHK_UNSET\n");
        let env = |a: &'static str, c: Option<&'static str>, unset: Option<&'static str>| {
            move |name: &str| match name {
                "SHK_A" => Some(a),
                "SHK_C" => c,
                "SHK_UNSET" => unset,
                _ => None,
            }
        };
        assert_eq!(unsuited(&reads, env("x\\y\nz=w", Some(""), None)), None);
        assert_eq!(
            unsuited(&reads, env("x\\y\nz=v", Some(""), None)),
            Some("SHK_A")
        );
        assert_eq!(
            unsuited(&reads, env("x\\y\nz=w", None, None)),
            Some("SHK_C")
        );
        assert_eq!(
            unsuited(&reads, env("x\\y\nz=w", Some(""), Some("now set"))),
            Some("SHK_UNSET")
        );
    }

    // a later run seeds from the newest finished session and deletes one without its lock file,
    // so that one stays with its lock, and every other session, finished or not, goes.
    #[test]
    fn only_the_newest_finished_session_stays_with_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let krate = dir.path().join("p-0abc");
        for name in [
            "s-ho1hx6r9o8-1qjomia-erfgnj6un8",
            "s-ho1hxgozz9-1llcpyr-2lsvlqh9h2",
            "s-ho1hxzzzzz-0kguwtp-working",
        ] {
            fs::create_dir_all(krate.join(name)).unwrap();
            fs::write(krate.join(name).join("dep-graph.bin"), "x").unwrap();
        }
        for name in [
            "s-ho1hx6r9o8-1qjomia.lock",
            "s-ho1hxgozz9-1llcpyr.lock",
            "s-ho1hxzzzzz-0kguwtp.lock",
        ] {
            fs::write(krate.join(name), "").unwrap();
        }
        keep_newest(dir.path(), DEP_INFO).unwrap();
        let mut left: Vec<String> = fs::read_dir(&krate)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "s-ho1hxgozz9-1llcpyr-2lsvlqh9h2",
                "s-ho1hxgozz9-1llcpyr.lock"
            ]
        );
        assert!(dir.path().join(READS).is_file());
    }
}
