//! a compile's incremental session as a warm directory the engine can keep and seed from: the
//! sessions as rustc left them, and the environment variables the compile read recorded beside
//! them.
//!
//! rustc collects a crate's sessions itself, inside its own run, so nothing here removes one; how
//! many it leaves differs by version, as docs/architecture/rust-incremental.md says under "What a
//! run replaces".

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// what an entry in a crate's incremental directory is, by its name, as rustc 1.99.0 and 1.100.0
/// name them (`rustc_incremental/src/persist/fs.rs`, `extract_timestamp_from_session_dir` and
/// `lock_file_path`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionName {
    /// `s-<time>-<random>-<hash>`: a finished session, its time in base 36.
    Finished { time: u128 },
    /// `s-<time>-<random>-working`: a session rustc is still writing.
    Working,
    /// `s-<time>-<random>.lock`: a session's lock file.
    Lock,
    /// anything else.
    Other,
}

impl SessionName {
    pub fn of(name: &str) -> Self {
        let Some(rest) = name.strip_prefix("s-") else {
            return Self::Other;
        };
        if name.ends_with(".lock") {
            return Self::Lock;
        }
        let mut parts = rest.splitn(3, '-');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(_), Some(_), Some("working")) => Self::Working,
            (Some(time), Some(_), Some(_)) => {
                u128::from_str_radix(time, 36).map_or(Self::Other, |time| Self::Finished { time })
            }
            _ => Self::Other,
        }
    }
}

/// the newest finished session in the crate's incremental directory `dir`, as rustc picks it, by
/// the time in its name, with that time.
pub fn newest_finished(dir: &Path) -> io::Result<Option<(u128, PathBuf)>> {
    let mut newest: Option<(u128, PathBuf)> = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let SessionName::Finished { time } =
            SessionName::of(&entry.file_name().to_string_lossy())
            && entry.file_type()?.is_dir()
            && newest.as_ref().is_none_or(|(at, _)| time > *at)
        {
            newest = Some((time, entry.path()));
        }
    }
    Ok(newest)
}

/// the file, at the top of the incremental directory, that holds the compile's environment reads,
/// one per line, as rustc 1.99.0's and 1.100.0's dep-info writes them after `# env-dep:`
/// (`write_out_deps`): `NAME=value` with `\`, newline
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

/// a value as rustc writes it in dep-info (`escape_dep_env`, `rustc_interface/src/passes.rs`, the
/// same at 1.99.0 and 1.100.0).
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
/// copied when it's linked anywhere else, leaving `from` for the work's removal. rustc links a
/// crate's metadata into its incremental session as a work product
/// (`rustc_interface/src/queries.rs`, at 1.99.0 and 1.100.0), and 1.100.0 gives a metadata it
/// reuses as a link of the earlier session's file (`rustc_metadata/src/rmeta/encoder.rs`). an
/// output sharing either inode would change a kept session's file when the output's directory goes
/// after its add, so the session would read as changed since it was kept. a move across mounts
/// copies too.
pub fn place_output(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if fs::symlink_metadata(from)?.nlink() > 1 {
        return fs::copy(from, to).map(drop);
    }
    match fs::rename(from, to) {
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => fs::copy(from, to).map(drop),
        moved => moved,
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
    // set empty, and `option_env!("SHK_UNSET")`; 1.100.0's `escape_dep_env` is the same.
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
        assert!(
            work.exists(),
            "a copy took its source before the work's removal"
        );
        fs::remove_file(&work).unwrap();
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

    #[test]
    fn a_session_directory_s_entries_are_named_as_rustc_names_them() {
        assert_eq!(
            SessionName::of("s-ho1hxzzzzz-0kguwtp-2x8e1i0c0v5nk"),
            SessionName::Finished {
                time: u128::from_str_radix("ho1hxzzzzz", 36).unwrap()
            }
        );
        assert_eq!(
            SessionName::of("s-ho1hxzzzzz-0kguwtp-working"),
            SessionName::Working
        );
        assert_eq!(
            SessionName::of("s-ho1hxzzzzz-0kguwtp.lock"),
            SessionName::Lock
        );
        assert_eq!(SessionName::of("query-cache.bin"), SessionName::Other);
        let directory = tempfile::tempdir().unwrap();
        for name in ["s-1-a-h", "s-2-a-h", "s-3-a-working", "s-2-a.lock"] {
            fs::create_dir(directory.path().join(name)).unwrap();
        }
        assert_eq!(
            newest_finished(directory.path()).unwrap(),
            Some((2, directory.path().join("s-2-a-h")))
        );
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
