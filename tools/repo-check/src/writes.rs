//! `repo-check writes`: runs a command, the workspace's tests in the gate, with every XDG
//! directory in a scratch home it makes, and names each path the command created, changed or
//! removed in the trees it's told to watch, outside that home and the paths it's told to skip. a
//! test that reaches past the directories it's given into the machine's own state is a finding
//! where it reached into a watched tree. HOME is left as it is, reached only where it's under
//! one: a test that falls back to it writes outside the scratch home, and the watch names that
//! write only then. it compares the trees before the command with the trees after it, so what a
//! test wrote and removed again before the command ended isn't seen.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// what a watched path is, as far as a write shows: its kind, size and change time. a write
/// that leaves the size the same still moves the change time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    directory: bool,
    size: u64,
    changed_ns: i128,
}

/// every path under the watched trees, but the skipped ones, as it was seen.
type Snapshot = BTreeMap<PathBuf, Seen>;

/// one XDG directory the command is given: its variable, its name in the scratch home, and
/// whether it's the user's alone, as the XDG base directory specification asks of the runtime
/// directory.
struct Xdg {
    variable: &'static str,
    name: &'static str,
    private: bool,
}

const XDG: [Xdg; 5] = [
    Xdg {
        variable: "XDG_CACHE_HOME",
        name: "cache",
        private: false,
    },
    Xdg {
        variable: "XDG_CONFIG_HOME",
        name: "config",
        private: false,
    },
    Xdg {
        variable: "XDG_DATA_HOME",
        name: "data",
        private: false,
    },
    Xdg {
        variable: "XDG_STATE_HOME",
        name: "state",
        private: false,
    },
    Xdg {
        variable: "XDG_RUNTIME_DIR",
        name: "runtime",
        private: true,
    },
];

/// one of `writes`' options, each taking a directory: the one table its parser and its help read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opt {
    Scratch,
    Watch,
    Skip,
}

impl Opt {
    const ALL: [Self; 3] = [Self::Scratch, Self::Watch, Self::Skip];

    const fn flag(self) -> &'static str {
        match self {
            Self::Scratch => "--scratch",
            Self::Watch => "--watch",
            Self::Skip => "--skip",
        }
    }

    /// how the help shows it: once, at least once, or any number of times.
    const fn shown(self) -> &'static str {
        match self {
            Self::Scratch => "--scratch <dir>",
            Self::Watch => "--watch <dir>...",
            Self::Skip => "[--skip <dir>...]",
        }
    }
}

/// `writes`' arguments as the help shows them.
pub(crate) fn usage() -> String {
    let options: Vec<&str> = Opt::ALL.map(Opt::shown).to_vec();
    format!("{} -- <command>...", options.join(" "))
}

/// what `writes` is asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Watch {
    scratch: PathBuf,
    watched: Vec<PathBuf>,
    skipped: Vec<PathBuf>,
    command: Vec<String>,
}

impl Watch {
    /// the options [`usage`] shows, then `--` and the command. parsed by hand, as every repo-check
    /// command is: the tool the gate builds first takes no argument crate for three flags.
    pub(crate) fn parse(args: &[String]) -> Result<Self, String> {
        let split = args
            .iter()
            .position(|arg| arg == "--")
            .ok_or("writes runs a command, given after `--`")?;
        let (options, command) = (&args[..split], &args[split + 1..]);
        if command.is_empty() {
            return Err("writes runs a command, given after `--`".to_owned());
        }
        let mut scratch = None;
        let (mut watched, mut skipped) = (Vec::new(), Vec::new());
        let mut options = options.iter();
        while let Some(option) = options.next() {
            let value = options
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| format!("{option} takes a directory"))?;
            let opt = Opt::ALL
                .into_iter()
                .find(|opt| opt.flag() == option)
                .ok_or_else(|| format!("writes doesn't take {option}"))?;
            match opt {
                Opt::Scratch => scratch = Some(value),
                Opt::Watch => watched.push(value),
                Opt::Skip => skipped.push(value),
            }
        }
        let scratch = scratch.ok_or("writes makes its scratch home where --scratch says")?;
        if watched.is_empty() {
            return Err("writes watches at least one tree, each given with --watch".to_owned());
        }
        Ok(Self {
            scratch,
            watched,
            skipped,
            command: command.to_vec(),
        })
    }
}

/// a path the command wrote outside its scratch home, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Written {
    pub(crate) path: PathBuf,
    pub(crate) how: How,
}

/// how a path changed across the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum How {
    Created,
    Changed,
    Removed,
}

impl std::fmt::Display for How {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Created => "created",
            Self::Changed => "changed",
            Self::Removed => "removed",
        })
    }
}

/// `path` as the walk compares it: canonical where it's there, else absolute, so a tree and a
/// path to skip in it given relative to the working directory meet as one would whole.
fn resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_owned())
}

/// runs `watch`'s command and gives its exit and every path it wrote outside what it's given.
pub(crate) fn run(watch: &Watch) -> Result<(ExitStatus, Vec<Written>), String> {
    std::fs::create_dir_all(&watch.scratch)
        .map_err(|e| format!("making {}: {e}", watch.scratch.display()))?;
    let scratch = std::fs::canonicalize(&watch.scratch)
        .map_err(|e| format!("finding {}: {e}", watch.scratch.display()))?;
    let mut skipped: Vec<PathBuf> = watch.skipped.iter().map(|path| resolved(path)).collect();
    skipped.push(scratch.clone());
    let watched: Vec<PathBuf> = watch.watched.iter().map(|path| resolved(path)).collect();
    let mut command = Command::new(&watch.command[0]);
    command.args(&watch.command[1..]);
    for xdg in &XDG {
        let dir = scratch.join(xdg.name);
        std::fs::create_dir_all(&dir).map_err(|e| format!("making {}: {e}", dir.display()))?;
        if xdg.private {
            std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .map_err(|e| format!("closing {}: {e}", dir.display()))?;
        }
        command.env(xdg.variable, dir);
    }
    let timed = |when: &str| {
        let start = std::time::Instant::now();
        let seen = snapshot(&watched, &skipped)?;
        // the watch's own cost, which the check's time holds beside the command's.
        eprintln!(
            "repo-check writes: {} paths walked {when} the command in {:.3} s",
            seen.len(),
            start.elapsed().as_secs_f64()
        );
        Ok::<_, String>(seen)
    };
    let before = timed("before")?;
    let status = command
        .status()
        .map_err(|e| format!("running {}: {e}", watch.command[0]))?;
    let after = timed("after")?;
    Ok((status, written(&before, &after)))
}

/// every path under `roots`, each root walked on a thread of its own, but those under `skipped`.
/// a root that isn't there is an empty tree.
fn snapshot(roots: &[PathBuf], skipped: &[PathBuf]) -> Result<Snapshot, String> {
    std::thread::scope(|scope| {
        let walks: Vec<_> = roots
            .iter()
            .map(|root| scope.spawn(move || walk(root, skipped)))
            .collect();
        let mut seen = Snapshot::new();
        for walk in walks {
            seen.extend(walk.join().expect("a walk doesn't panic")?);
        }
        Ok(seen)
    })
}

fn walk(root: &Path, skipped: &[PathBuf]) -> Result<Snapshot, String> {
    let mut seen = Snapshot::new();
    let mut stack = vec![root.to_owned()];
    while let Some(path) = stack.pop() {
        if skipped.iter().any(|skip| path.starts_with(skip)) {
            continue;
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("reading {}: {error}", path.display())),
        };
        let directory = meta.is_dir();
        seen.insert(
            path.clone(),
            Seen {
                directory,
                size: if directory { 0 } else { meta.len() },
                changed_ns: i128::from(meta.ctime()) * 1_000_000_000
                    + i128::from(meta.ctime_nsec()),
            },
        );
        if directory {
            let entries = match std::fs::read_dir(&path) {
                Ok(entries) => entries,
                // a directory the command's user can't list is one it can't have written in.
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
                Err(error) => return Err(format!("listing {}: {error}", path.display())),
            };
            for entry in entries {
                let entry = entry.map_err(|e| format!("listing {}: {e}", path.display()))?;
                stack.push(entry.path());
            }
        }
    }
    Ok(seen)
}

/// every path `after` has that `before` didn't, every one it lost, and every one that changed.
/// a directory whose entries changed is named by those entries, never on its own: its change
/// time moves with them.
fn written(before: &Snapshot, after: &Snapshot) -> Vec<Written> {
    let mut found = Vec::new();
    for (path, now) in after {
        match before.get(path) {
            None => found.push(Written {
                path: path.clone(),
                how: How::Created,
            }),
            Some(was) if was != now && !(was.directory && now.directory) => found.push(Written {
                path: path.clone(),
                how: How::Changed,
            }),
            Some(_) => {}
        }
    }
    for path in before.keys() {
        if !after.contains_key(path) {
            found.push(Written {
                path: path.clone(),
                how: How::Removed,
            });
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch(directory: &Path, script: &str) -> Watch {
        let args: Vec<String> = [
            "--scratch",
            &directory.join("scratch").display().to_string(),
            "--watch",
            &directory.join("watched").display().to_string(),
            "--skip",
            &directory.join("watched/target").display().to_string(),
            "--",
            "sh",
            "-c",
            script,
        ]
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect();
        Watch::parse(&args).unwrap()
    }

    // a command that writes in a watched tree is named for each path it created, changed or
    // removed there; what it writes in its XDG directories, which are in the scratch home, and
    // under a skipped path, isn't.
    #[test]
    fn a_write_outside_the_scratch_home_is_named() {
        let directory = tempfile::tempdir().unwrap();
        let watched = directory.path().join("watched");
        std::fs::create_dir_all(watched.join("target")).unwrap();
        std::fs::write(watched.join("kept"), "a").unwrap();
        std::fs::write(watched.join("gone"), "a").unwrap();
        let planted = format!(
            "echo leak > {w}/leak && echo b >> {w}/kept && rm {w}/gone && \
             echo ok > \"$XDG_STATE_HOME/ok\" && echo ok > \"$XDG_CACHE_HOME/ok\" && \
             echo built > {w}/target/out",
            w = watched.display()
        );
        let (status, found) = run(&watch(directory.path(), &planted)).unwrap();
        assert!(status.success());
        let named: Vec<(PathBuf, How)> = found.into_iter().map(|w| (w.path, w.how)).collect();
        assert_eq!(
            named,
            [
                (watched.join("gone"), How::Removed),
                (watched.join("kept"), How::Changed),
                (watched.join("leak"), How::Created),
            ]
        );
    }

    // a command that keeps to its XDG directories writes nothing the watch names, and its XDG
    // directories are under the scratch home, never HOME.
    #[test]
    fn a_command_that_keeps_to_its_scratch_home_is_clean() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("watched")).unwrap();
        let scratch = std::fs::canonicalize(directory.path())
            .unwrap()
            .join("scratch");
        let script = format!(
            "case \"$XDG_STATE_HOME$XDG_CACHE_HOME$XDG_CONFIG_HOME$XDG_DATA_HOME$XDG_RUNTIME_DIR\" in \
             *{s}/state{s}/cache{s}/config{s}/data{s}/runtime*) mkdir \"$XDG_CACHE_HOME/x\" ;; \
             *) exit 9 ;; esac",
            s = scratch.display()
        );
        let (status, found) = run(&watch(directory.path(), &script)).unwrap();
        assert!(
            status.success(),
            "the XDG directories weren't the scratch home's"
        );
        assert_eq!(found, []);
    }

    // a watched tree and a skipped path given relative to where the check runs, as a developer
    // gives `--watch . --skip ./target`, skip as they would given whole: a build's output under
    // the skipped path isn't named, and a write beside it is.
    #[test]
    fn a_relative_watch_skips_its_relative_skip() {
        let directory = tempfile::tempdir().unwrap();
        let watched = directory.path().join("watched");
        std::fs::create_dir_all(watched.join("target")).unwrap();
        // the same directories, as paths from this test's working directory.
        let here = std::env::current_dir().unwrap();
        let up: PathBuf = here.components().skip(1).map(|_| "..").collect();
        let relative = |path: &Path| up.join(path.strip_prefix("/").unwrap());
        let args: Vec<String> = [
            "--scratch".to_owned(),
            directory.path().join("scratch").display().to_string(),
            "--watch".to_owned(),
            relative(&watched).display().to_string(),
            "--skip".to_owned(),
            relative(&watched.join("target")).display().to_string(),
            "--".to_owned(),
            "sh".to_owned(),
            "-c".to_owned(),
            format!(
                "echo built > {w}/target/out && echo leak > {w}/leak",
                w = watched.display()
            ),
        ]
        .to_vec();
        let (status, found) = run(&Watch::parse(&args).unwrap()).unwrap();
        assert!(status.success());
        let named: Vec<PathBuf> = found.into_iter().map(|written| written.path).collect();
        assert_eq!(named, [watched.canonicalize().unwrap().join("leak")]);
    }

    // a command line without its command, scratch home or a watched tree is refused by name.
    #[test]
    fn a_watch_without_its_parts_is_refused() {
        let parse = |args: &[&str]| {
            Watch::parse(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
        };
        assert!(parse(&["--scratch", "s", "--watch", "w"]).is_err());
        assert!(parse(&["--watch", "w", "--", "true"]).is_err());
        assert!(parse(&["--scratch", "s", "--", "true"]).is_err());
        assert!(parse(&["--scratch", "s", "--watch", "w", "--", "true"]).is_ok());
    }
}
