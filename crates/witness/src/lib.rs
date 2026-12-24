//! what a derivation's build says of what it could see, as one line of JSON, and the rule that
//! judges it. the crate is an input of every derivation, built from its own files and
//! shikumi-closed's alone, so it takes no crate that takes another.
//! docs/architecture/sandbox.md, "What a build says of its sandbox", says what the line can't tell.

pub mod copy;
pub mod show;

use std::fmt::Write as _;

pub use show::AsFound;

/// the line's `schema`, which tells it from anything else a builder prints.
pub const SCHEMA: &str = "shikumi.witness";
pub const MAJOR: u32 = 1;
pub const MINOR: u32 = 0;

/// where the program is in its package.
pub const PROGRAM: &str = "bin/shikumi-witness";

/// where a sandboxed builder works.
pub const BUILD_DIR: &str = "/build";

/// the most differences a line names. a build with none of a sandbox sees every mount of its
/// machine, and the first few say as much as all of them.
pub const NAMED: usize = 16;

/// where a daemon's Linux sandbox mounts something for every builder, beside the inputs: its root,
/// a shell, the build's directory, devices and the kernel's filesystems. read inside the sandboxes
/// of CppNix 2.35.3, Determinate Nix 3.24.2, and Lix 2.95.4 and 2.96.0 at their default settings.
/// a device a machine lacks, such as `/dev/kvm`, isn't mounted.
const MOUNTS: &[&str] = &[
    "/",
    "/bin/sh",
    BUILD_DIR,
    "/dev/full",
    "/dev/kvm",
    "/dev/null",
    "/dev/ptmx",
    "/dev/pts",
    "/dev/random",
    "/dev/shm",
    "/dev/tty",
    "/dev/urandom",
    "/dev/zero",
    "/proc",
];

/// every other name a daemon's Linux sandbox puts in the directories it makes, beside [`MOUNTS`]
/// and its store, for a build that isn't a fetch. read from the sources of CppNix 2.35.3,
/// Determinate Nix 3.24.2, and Lix 2.95.4 and 2.96.0.
const NAMES: &[&str] = &[
    "/bin",
    "/dev",
    "/dev/fd",
    "/dev/stderr",
    "/dev/stdin",
    "/dev/stdout",
    "/etc",
    "/etc/group",
    "/etc/hosts",
    "/etc/passwd",
    "/tmp",
];

shikumi_closed::closed_set! {
    /// a way a build's view differs from a daemon's sandbox. `name` is how the line writes it.
    pub enum Unlike (name: &'static str) {
        /// it doesn't work in [`BUILD_DIR`]. `at` is where it does.
        WorkingDirectory => { name: "working-directory" },
        /// it isn't the first process it can see.
        Processes => { name: "processes" },
        /// it can name users besides its own.
        Users => { name: "users" },
        /// it can see a network interface besides the loopback. `at` is its name.
        Interface => { name: "interface" },
        /// something is mounted that the sandbox doesn't mount. `at` is where.
        Mount => { name: "mount" },
        /// a directory the sandbox makes has a name it doesn't put there. `at` is the path.
        Added => { name: "added" },
        /// something it judges by couldn't be read. `at` is what.
        Unread => { name: "unread" },
    }
}

/// what a build read of its own view. each text is a file's, or none where it couldn't be read.
#[derive(Debug, Clone, Copy)]
pub struct Sight<'a> {
    pub working_directory: Option<&'a str>,
    /// the build's own process id.
    pub process: u32,
    /// `/proc/self/uid_map`.
    pub users: Option<&'a str>,
    /// `/proc/net/dev`.
    pub interfaces: Option<&'a str>,
    /// `/proc/self/mountinfo`.
    pub mounts: Option<&'a str>,
    /// the store's directory, below which each input is mounted.
    pub store: &'a str,
}

/// one difference: its kind, and where it is.
pub type Difference = (Unlike, String);

impl Sight<'_> {
    /// every way the view differs from a daemon's sandbox, in the set's order. none is what a
    /// sandboxed build sees.
    pub fn differences(&self) -> Vec<Difference> {
        let mut found = Vec::new();
        match self.working_directory {
            Some(BUILD_DIR) => {}
            Some(at) => found.push((Unlike::WorkingDirectory, at.to_owned())),
            None => found.push((Unlike::Unread, "the working directory".to_owned())),
        }
        if self.process != 1 {
            found.push((Unlike::Processes, format!("process {}", self.process)));
        }
        match self.users {
            Some(map) if names_one_user(map) => {}
            Some(_) => found.push((Unlike::Users, "/proc/self/uid_map".to_owned())),
            None => found.push((Unlike::Unread, "/proc/self/uid_map".to_owned())),
        }
        match self.interfaces {
            Some(table) => found.extend(
                interfaces(table)
                    .filter(|name| *name != "lo")
                    .map(|name| (Unlike::Interface, name.to_owned())),
            ),
            None => found.push((Unlike::Unread, "/proc/net/dev".to_owned())),
        }
        match self.mounts {
            Some(table) => found.extend(
                table
                    .lines()
                    .filter_map(|line| line.split(' ').nth(4))
                    .map(unescaped)
                    .filter(|at| !self.mounted_for_a_builder(at))
                    .map(|at| (Unlike::Mount, at)),
            ),
            None => found.push((Unlike::Unread, "/proc/self/mountinfo".to_owned())),
        }
        found
    }

    /// whether a daemon's sandbox mounts something at `at`: what every builder gets, the store, or
    /// a store path in it.
    fn mounted_for_a_builder(&self, at: &str) -> bool {
        MOUNTS.contains(&at) || is_in_store(self.store, at)
    }
}

/// whether `at` is the store or a store path in it.
fn is_in_store(store: &str, at: &str) -> bool {
    at.strip_prefix(store)
        .is_some_and(|below| below.is_empty() || below.strip_prefix('/').is_some_and(is_store_name))
}

/// a directory and the names in it, or none where it couldn't be read.
pub type Listing = (String, Option<Vec<String>>);

/// the directories whose names [`added`] judges: each one a daemon's sandbox makes, but for
/// [`BUILD_DIR`], where the daemon puts a derivation's own files.
pub fn judged_directories(store: &str) -> Vec<String> {
    let mut at: Vec<String> = ["/", "/bin", "/dev", "/etc", "/tmp"]
        .map(str::to_owned)
        .into();
    let above = store.match_indices('/').map(|(end, _)| &store[..end]);
    at.extend(above.filter(|above| !above.is_empty()).map(str::to_owned));
    at.push(store.to_owned());
    at
}

/// each name in `listings` that a daemon's sandbox doesn't put there. a daemon given a symlink as a
/// path to add copies it, so no mount shows it. it's asked only of a view that differs in nothing
/// else, since one that isn't a sandbox's lists its machine's whole store.
pub fn added(store: &str, listings: &[Listing]) -> Vec<Difference> {
    let mut found = Vec::new();
    for (directory, names) in listings {
        let Some(names) = names else {
            found.push((Unlike::Unread, directory.clone()));
            continue;
        };
        let within = directory.trim_end_matches('/');
        found.extend(
            names
                .iter()
                .map(|name| format!("{within}/{name}"))
                .filter(|at| !is_named_for_a_builder(store, at))
                .map(|at| (Unlike::Added, at)),
        );
    }
    found
}

/// whether a daemon's sandbox puts something at `at`: one of its own names, a directory above the
/// store, the store, or a store path in it.
fn is_named_for_a_builder(store: &str, at: &str) -> bool {
    MOUNTS.contains(&at)
        || NAMES.contains(&at)
        || store
            .strip_prefix(at)
            .is_some_and(|below| below.starts_with('/'))
        || is_in_store(store, at)
}

/// whether `name` is a store path's own name: a hash of 32 characters, a dash and a name.
fn is_store_name(name: &str) -> bool {
    name.split_once('-').is_some_and(|(hash, name)| {
        hash.len() == 32
            && hash.bytes().all(|byte| byte.is_ascii_alphanumeric())
            && !name.is_empty()
            && !name.contains('/')
    })
}

/// whether a uid map names one user alone, in one line of three numbers whose last, the count, is
/// one.
fn names_one_user(map: &str) -> bool {
    let mut lines = map.lines().filter(|line| !line.trim().is_empty());
    let only = lines.next();
    lines.next().is_none()
        && only.is_some_and(|line| line.split_ascii_whitespace().nth(2) == Some("1"))
}

/// each interface `/proc/net/dev` lists, after its two lines of headings.
fn interfaces(table: &str) -> impl Iterator<Item = &str> {
    table
        .lines()
        .skip(2)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, _)| name.trim())
}

/// a mount point as the kernel wrote it, its spaces, tabs, newlines and backslashes back from the
/// three octal digits it writes each as (Linux v7.3, fs/proc_namespace.c, `mangle`).
fn unescaped(at: &str) -> String {
    let mut out = Vec::with_capacity(at.len());
    let mut rest = at.as_bytes();
    while let [byte, after @ ..] = rest {
        rest = after;
        let digits = after.get(..3).filter(|_| *byte == b'\\');
        let code = digits
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match code {
            Some(code) => {
                out.push(code);
                rest = &after[3..];
            }
            None => out.push(*byte),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// whether `text`, a line a store quotes, whatever it puts before it, is a build's own.
pub fn is_in(text: &str) -> bool {
    text.contains(&format!("{{\"schema\":\"{SCHEMA}\""))
}

/// what comes before each source the program shows as its sorted copy, among its own arguments.
pub const SORTED: &str = "--sorted";

/// a source a unit was shown as the store has it: its path, and why.
pub type Found = (String, AsFound);

/// the line a build with these differences prints, ending in a newline, with each source it was
/// told to show sorted and couldn't.
pub fn line(differences: &[Difference], as_found: &[Found]) -> String {
    let mut out = format!(
        "{{\"schema\":\"{SCHEMA}\",\"version\":{{\"major\":{MAJOR},\"minor\":{MINOR}}},\
         \"sandboxed\":{},\"unlike\":[",
        differences.is_empty()
    );
    for (index, (what, at)) in differences.iter().take(NAMED).enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str("{\"what\":\"");
        out.push_str(what.name());
        out.push_str("\",\"at\":\"");
        escape(at, &mut out);
        out.push_str("\"}");
    }
    let more = differences.len().saturating_sub(NAMED);
    out.push_str(&format!("],\"more\":{more},\"as_found\":["));
    for (index, (at, why)) in as_found.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str("{\"at\":\"");
        escape(at, &mut out);
        out.push_str("\",\"why\":\"");
        out.push_str(why.name());
        out.push_str("\"}");
    }
    out.push_str("]}\n");
    out
}

/// appends `text` as the inside of a JSON string.
fn escape(text: &str, out: &mut String) {
    for character in text.chars() {
        match character {
            '"' | '\\' => {
                out.push('\\');
                out.push(character);
            }
            control if control.is_control() => {
                write!(out, "\\u{:04x}", u32::from(control)).expect("a String takes any write");
            }
            other => out.push(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORE: &str = "/nix/store";
    const NET: &str =
        "Inter-|   Receive |  Transmit\n face |bytes |bytes\n    lo:       0       0\n";

    /// a mount table with something at each of `at`.
    fn mounts(at: &[&str]) -> String {
        at.iter()
            .map(|at| format!("359 363 0:58 / {at} rw,relatime - tmpfs none rw\n"))
            .collect()
    }

    /// what a sandboxed builder sees, as each implementation's default sandbox showed it.
    fn sandboxed(mounts: &str) -> Sight<'_> {
        Sight {
            working_directory: Some("/build"),
            process: 1,
            users: Some("      1000      30001          1\n"),
            interfaces: Some(NET),
            mounts: Some(mounts),
            store: STORE,
        }
    }

    fn plain() -> String {
        let input = format!("{STORE}/iky2l95pqxds5la2933s5nqnnyp9fkib-probe");
        let mut at = MOUNTS.to_vec();
        at.extend([STORE, &input]);
        mounts(&at)
    }

    #[test]
    fn a_daemon_s_own_sandbox_differs_in_nothing() {
        assert_eq!(sandboxed(&plain()).differences(), []);
    }

    // a path an admin added shows wherever it is: under a directory the sandbox has, in the store
    // under a name no store path has, or below one of the sandbox's own mounts.
    #[test]
    fn a_mount_the_sandbox_does_not_make_is_named() {
        for at in [
            "/etc/planted",
            "/nix/store/shared",
            "/build/cache",
            "/dev",
            "/nix/storeroom",
        ] {
            let table = plain() + &mounts(&[at]);
            assert_eq!(
                sandboxed(&table).differences(),
                [(Unlike::Mount, at.to_owned())]
            );
        }
        let table = plain() + &mounts(&["/etc/with\\040space\\134"]);
        assert_eq!(
            sandboxed(&table).differences(),
            [(Unlike::Mount, "/etc/with space\\".to_owned())]
        );
    }

    /// what a sandboxed build lists, with `more` in the directory it names.
    fn listed(store: &str, more: &[(&str, &str)]) -> Vec<Listing> {
        judged_directories(store)
            .into_iter()
            .map(|at| {
                let within = at.trim_end_matches('/').to_owned();
                let below = |path: &str| {
                    let name = path.strip_prefix(&within)?.strip_prefix('/')?;
                    (!name.is_empty()).then(|| name.split('/').next().unwrap_or(name).to_owned())
                };
                let mut names: Vec<String> = NAMES.iter().copied().filter_map(below).collect();
                names.extend(below(&format!(
                    "{store}/iky2l95pqxds5la2933s5nqnnyp9fkib-probe"
                )));
                names.extend(
                    more.iter()
                        .filter(|(directory, _)| *directory == at)
                        .map(|(_, name)| (*name).to_owned()),
                );
                (at, Some(names))
            })
            .collect()
    }

    // a symlink a daemon copies into its sandbox is no mount, and shows only as a name, wherever
    // the sandbox makes a directory. a store path's own name is an input's, which it can't be told
    // from.
    #[test]
    fn a_name_the_sandbox_does_not_put_there_is_named() {
        for store in [STORE, "/data/nix/store"] {
            assert_eq!(added(store, &listed(store, &[])), []);
            for (directory, name) in [
                ("/", "usr"),
                ("/bin", "bash"),
                ("/dev", "sda"),
                ("/etc", "planted"),
                ("/tmp", "left"),
                (store, "shared"),
            ] {
                let at = format!("{}/{name}", directory.trim_end_matches('/'));
                assert_eq!(
                    added(store, &listed(store, &[(directory, name)])),
                    [(Unlike::Added, at)]
                );
            }
        }
        let input = (STORE, "0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-linked");
        assert_eq!(added(STORE, &listed(STORE, &[input])), []);
        assert_eq!(
            added(STORE, &[("/etc".to_owned(), None)]),
            [(Unlike::Unread, "/etc".to_owned())]
        );
    }

    // each thing a build judges by is enough alone, so a daemon that hides only part of its machine
    // is never taken for one that sandboxes. one that can't be read counts against it.
    #[test]
    fn each_sign_of_no_sandbox_is_enough_alone() {
        let table = plain();
        let whole = sandboxed(&table);
        let net = format!("{NET}  eth0: 1 2\n");
        let cases = [
            (
                Sight {
                    working_directory: Some("/nix/var/nix/builds/nix-1"),
                    ..whole
                },
                Unlike::WorkingDirectory,
            ),
            (
                Sight {
                    process: 1113,
                    ..whole
                },
                Unlike::Processes,
            ),
            (
                Sight {
                    users: Some("         0          0 4294967295\n"),
                    ..whole
                },
                Unlike::Users,
            ),
            (
                Sight {
                    users: Some("0 0 1\n1 100000 1\n"),
                    ..whole
                },
                Unlike::Users,
            ),
            (
                Sight {
                    interfaces: Some(&net),
                    ..whole
                },
                Unlike::Interface,
            ),
            (
                Sight {
                    working_directory: None,
                    ..whole
                },
                Unlike::Unread,
            ),
            (
                Sight {
                    users: None,
                    ..whole
                },
                Unlike::Unread,
            ),
            (
                Sight {
                    interfaces: None,
                    ..whole
                },
                Unlike::Unread,
            ),
            (
                Sight {
                    mounts: None,
                    ..whole
                },
                Unlike::Unread,
            ),
        ];
        for (sight, unlike) in cases {
            let found: Vec<Unlike> = sight.differences().iter().map(|(what, _)| *what).collect();
            assert_eq!(found, [unlike], "{sight:?}");
        }
    }

    // the line is one line of JSON whatever a mount is called, names no more than it says it does,
    // and says how many it left out.
    #[test]
    fn a_line_is_one_line_of_json_and_counts_what_it_leaves_out() {
        assert_eq!(
            line(&[], &[]),
            "{\"schema\":\"shikumi.witness\",\"version\":{\"major\":1,\"minor\":0},\
             \"sandboxed\":true,\"unlike\":[],\"more\":0,\"as_found\":[]}\n"
        );
        let odd = "/etc/a \"b\"\\\n\u{1}";
        let differences = vec![(Unlike::Mount, odd.to_owned()); NAMED + 3];
        let written = line(&differences, &[(odd.to_owned(), AsFound::Space)]);
        assert_eq!(written.matches('\n').count(), 1);
        let read: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(read["sandboxed"], false);
        assert_eq!(read["more"], 3);
        assert_eq!(read["unlike"].as_array().unwrap().len(), NAMED);
        assert_eq!(read["unlike"][0]["what"], "mount");
        assert_eq!(read["unlike"][0]["at"], odd);
        assert_eq!(read["as_found"][0]["at"], odd);
        assert_eq!(read["as_found"][0]["why"], "space");
        assert!(is_in(&format!("  > {written}")) && !is_in("{\"schema\":\"other\"}"));
    }
}
