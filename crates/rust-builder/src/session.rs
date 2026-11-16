//! a compile's incremental session as a warm directory the engine can keep and seed from: the
//! sessions as rustc left them, and the environment variables the compile read recorded beside
//! them.
//!
//! rustc 1.99.0 keeps a crate's sessions in `<dir>/<crate>-<id>/`, each `s-<time>-<random>-<hash>`
//! once finished and `s-<time>-<random>-working` while running, with a lock file
//! `s-<time>-<random>.lock` beside each, and collects them itself: when it loads a session and
//! again once it has finished its own, it deletes every finished session but its own and the most
//! recent other (`rustc_incremental/src/persist/load.rs` 197-205, `persist/fs.rs` 296-350 and
//! 590-866, `all_except_most_recent`). so a crate keeps two sessions at most, and nothing here
//! removes one: rustc's deletion happens inside its own run, after the engine checked the session
//! it lent and before it keeps the one rustc left.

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

/// moves the output `from`, in rustc's work directory, to `to` in the unit's output: renamed, or
/// copied when it's linked anywhere else. rustc links a crate's metadata into its incremental
/// session (rustc 1.99.0 saves it as a work product, `metadata.rmeta`), and an output sharing that
/// inode would change the kept session's file when the output's directory goes after its add, so
/// the session would read as changed since it was kept. a move across mounts copies too.
pub fn place_output(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if fs::symlink_metadata(from)?.nlink() > 1 {
        fs::copy(from, to)?;
        return fs::remove_file(from);
    }
    match fs::rename(from, to) {
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
            fs::copy(from, to)?;
            fs::remove_file(from)
        }
        moved => moved,
    }
}

/// the name, inside a compile's output, the owned sandbox lends the run its incremental session
/// under, for the length of the run; the engine takes it back out before anything reads the
/// output. no file rustc writes has this name.
pub const SESSION_IN_OUTPUT: &str = ".shikumi-session";

/// where a compile writing its output at `out` keeps its incremental session: the one lent in its
/// output, if the action gives it a session and one was lent, so rustc's work, its links into the
/// session and the moves into the output are on the output's one mount; otherwise `given`, the
/// fixed path a derivation's build keeps one at, which goes with the build. rustc's incremental
/// directory is untracked (rustc 1.99.0 `rustc_session/src/options.rs`, `incremental`), and a
/// session is found by crate name and id inside it (`rustc_incremental/src/persist/fs.rs`,
/// `crate_path`), so where the directory is costs no reuse.
pub fn session_dir(out: &Path, given: Option<&str>) -> Option<String> {
    let lent = out.join(SESSION_IN_OUTPUT);
    match given {
        Some(_) if lent.is_dir() => Some(lent.to_string_lossy().into_owned()),
        given => given.map(str::to_owned),
    }
}

/// writes the compile's environment reads, from its dep-info, beside its sessions in `dir`.
pub fn record_env_reads(dir: &Path, dep_info: &str) -> io::Result<()> {
    fs::write(dir.join(READS), env_reads(dep_info))
}

#[cfg(test)]
mod tests {
    use super::*;

    // what rustc 1.99.0 wrote for `env!("SHK_A")` set to `x\y`, newline, `z=w`, `env!("SHK_C")`
    // set empty, and `option_env!("SHK_UNSET")`.
    const DEP_INFO: &str = "lib.d: lib.rs\n\nlib.rs:\n\n# env-dep:SHK_A=x\\\\y\\nz=w\n# env-dep:SHK_C=\n# env-dep:SHK_UNSET\n";

    // rustc links a finished crate's metadata into its session as one of its files: the output
    // that metadata goes to shares no inode with the session, so removing the output once it's
    // added leaves the kept session as keep recorded it.
    #[test]
    fn an_output_rustc_shares_with_the_session_is_placed_apart_from_it() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let (work, session, out) = (
            directory.path().join("libc.rmeta"),
            directory.path().join("metadata.rmeta"),
            directory.path().join("out.rmeta"),
        );
        fs::write(&work, "metadata").unwrap();
        fs::hard_link(&work, &session).unwrap();
        place_output(&work, &out).unwrap();
        assert!(!work.exists());
        // what keep records, once the builder's run is over.
        let kept = fs::metadata(&session).unwrap();
        assert_eq!(fs::read_to_string(&out).unwrap(), "metadata");
        fs::remove_file(&out).unwrap();
        let now = fs::metadata(&session).unwrap();
        assert_eq!(
            (now.ino(), now.nlink(), now.ctime(), now.ctime_nsec()),
            (kept.ino(), kept.nlink(), kept.ctime(), kept.ctime_nsec()),
            "removing the output changed the session's file"
        );
        // a file only the work directory holds moves whole, keeping its inode.
        let alone = directory.path().join("libc.rlib");
        fs::write(&alone, "rlib").unwrap();
        let inode = fs::metadata(&alone).unwrap().ino();
        place_output(&alone, &directory.path().join("out.rlib")).unwrap();
        assert_eq!(
            fs::metadata(directory.path().join("out.rlib"))
                .unwrap()
                .ino(),
            inode
        );
    }

    // a compile keeps its session where it was lent one, inside its output; a compile given no
    // session keeps none, even with one lent; one lent nothing keeps the path its action gives.
    #[test]
    fn a_compile_keeps_its_session_where_it_was_lent_one_and_only_when_it_keeps_one() {
        let directory = tempfile::tempdir().unwrap();
        let out = directory.path().join("out");
        fs::create_dir(&out).unwrap();
        let given = Some("/build/incremental");
        assert_eq!(session_dir(&out, given).as_deref(), given);
        fs::create_dir(out.join(SESSION_IN_OUTPUT)).unwrap();
        let lent = out.join(SESSION_IN_OUTPUT).to_string_lossy().into_owned();
        assert_eq!(session_dir(&out, given), Some(lent));
        assert_eq!(session_dir(&out, None), None);
    }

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

    // the sessions rustc left are the session that's kept, every one of them: it collects its own,
    // so the builder writes what the compile read beside them and leaves them as they are.
    #[test]
    fn recording_the_reads_leaves_every_session_rustc_left() {
        let dir = tempfile::tempdir().unwrap();
        let krate = dir.path().join("p-0abc");
        let names = [
            "s-ho1hx6r9o8-1qjomia-erfgnj6un8",
            "s-ho1hx6r9o8-1qjomia.lock",
            "s-ho1hxgozz9-1llcpyr-2lsvlqh9h2",
            "s-ho1hxgozz9-1llcpyr.lock",
        ];
        fs::create_dir_all(&krate).unwrap();
        for name in names {
            match name.ends_with(".lock") {
                true => fs::write(krate.join(name), "").unwrap(),
                false => fs::create_dir(krate.join(name)).unwrap(),
            }
        }
        record_env_reads(dir.path(), DEP_INFO).unwrap();
        let mut left: Vec<String> = fs::read_dir(&krate)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, names);
        assert_eq!(
            fs::read_to_string(dir.path().join(READS)).unwrap(),
            env_reads(DEP_INFO)
        );
    }
}
