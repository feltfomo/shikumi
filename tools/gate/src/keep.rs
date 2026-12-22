//! the dependency builds a green gate keeps for the next one. each is rooted under the main
//! checkout's `.runtime/gate/kept/<lock>/`, where `<lock>` is `Cargo.lock`'s Git blob hash. one
//! record there names every path the keep holds or has let go. `docs/guides/contributing.md`, in
//! "What it keeps", says what's kept, when it's let go and who frees it.

use shikumi_closed::ClosedSet;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// under the main checkout's root. `.runtime/` is gitignored.
const KEPT: &str = ".runtime/gate/kept";

/// the record's name inside `KEPT`, beside one directory of roots per lock, whose names are hex.
const RECORD: &str = "record";

/// held while the record is read and rewritten, since gates in two worktrees can end together.
const RECORD_LOCK: &str = "record.lock";

/// the bytes the keep may hold across every lock. a set that would take it past this isn't kept.
pub(crate) const CAP: u64 = 2_000_000_000;

/// the record's first line. a file with any other is from another format and isn't read.
const HEADER: &str = "shikumi-gate-kept 1";

/// the branch a row names when the gated tree's HEAD is detached. Git refuses it as a branch name.
const DETACHED: &str = "HEAD";

/// prints each dependency build's output and derivation, one `<name> <out> <drv>` line each.
const LISTING: &str = "builds: builtins.concatStringsSep \"\" (builtins.attrValues \
    (builtins.mapAttrs (name: build: builtins.unsafeDiscardStringContext \
    \"${name} ${build.outPath} ${build.drvPath}\\n\") builds))";

/// the programs the keep runs, the one way the machine's Nix and Git reach it.
#[derive(Debug, Clone)]
pub(crate) struct Tools {
    pub(crate) nix: OsString,
    pub(crate) nix_store: OsString,
    pub(crate) git: OsString,
}

impl Tools {
    pub(crate) fn from_path() -> Tools {
        Tools {
            nix: "nix".into(),
            nix_store: "nix-store".into(),
            git: "git".into(),
        }
    }
}

shikumi_closed::closed_set! {
    /// what the keep's first-argument commands print for the store-delete tool.
    pub(crate) enum Release (word: &'static str) {
        /// `gate release`: lets every kept set go, then lists every path let go.
        Everything => { word: "release" },
        /// `gate released`: lists what's been let go and not yet freed.
        Released => { word: "released" },
    }
}

impl Release {
    /// the command a gate's first argument names, if it names one. Nix's own arguments start with
    /// `-` or are a flake reference, so neither word is one of them.
    pub(crate) fn named(arg: &OsStr) -> Option<Release> {
        Release::find_by(Release::word, arg)
    }
}

#[derive(Debug)]
pub(crate) struct KeepError(String);

impl fmt::Display for KeepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KeepError {}

impl From<io::Error> for KeepError {
    fn from(error: io::Error) -> KeepError {
        KeepError(error.to_string())
    }
}

shikumi_closed::closed_set! {
    enum State (word: &'static str) {
        /// held live by a root under `KEPT`, or by its output's root, for a deriver.
        Kept => { word: "kept" },
        /// its root is gone, and it waits for the store-delete tool.
        Released => { word: "released" },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    state: State,
    bytes: u64,
    lock: String,
    branch: String,
    path: String,
    /// the output whose root holds it. that's itself, or a deriver's output.
    rooted_by: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Record {
    rows: Vec<Row>,
}

impl Record {
    /// a store path, a lock's hash and a branch name hold no whitespace, so a line splits on it.
    fn render(&self) -> String {
        let mut out = format!("{HEADER}\n");
        for row in &self.rows {
            out += &format!(
                "{} {} {} {} {} {}\n",
                row.state.word(),
                row.bytes,
                row.lock,
                row.branch,
                row.path,
                row.rooted_by
            );
        }
        out
    }

    fn parse(text: &str) -> Result<Record, KeepError> {
        let mut lines = text.lines();
        if lines.next() != Some(HEADER) {
            return Err(KeepError(format!("its first line isn't `{HEADER}`")));
        }
        let rows = lines
            .map(|line| {
                let bad = || KeepError(format!("line `{line}` doesn't parse"));
                let words: Vec<&str> = line.split_whitespace().collect();
                let [state, bytes, lock, branch, path, rooted_by] = words[..] else {
                    return Err(bad());
                };
                Ok(Row {
                    state: State::find_by(State::word, state).ok_or_else(bad)?,
                    bytes: bytes.parse().map_err(|_| bad())?,
                    lock: lock.to_owned(),
                    branch: branch.to_owned(),
                    path: path.to_owned(),
                    rooted_by: rooted_by.to_owned(),
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Record { rows })
    }

    fn kept_bytes(&self, lock: impl Fn(&str) -> bool) -> u64 {
        self.rows
            .iter()
            .filter(|row| row.state == State::Kept && lock(&row.lock))
            .map(|row| row.bytes)
            .sum()
    }

    fn locks(&self) -> BTreeSet<&str> {
        self.rows
            .iter()
            .filter(|row| row.state == State::Kept)
            .map(|row| row.lock.as_str())
            .collect()
    }
}

/// the record and the directory of roots, held under the record's lock while they're open.
struct Kept {
    dir: PathBuf,
    record: Record,
    _held: File,
}

impl Kept {
    fn open(main: &Path) -> Result<Kept, KeepError> {
        let dir = main.join(KEPT);
        fs::create_dir_all(&dir)?;
        let held = File::create(dir.join(RECORD_LOCK))?;
        held.lock()?;
        let record = match fs::read_to_string(dir.join(RECORD)) {
            Ok(text) => Record::parse(&text).map_err(|error| {
                KeepError(format!(
                    "the record in {} isn't read: {error}",
                    dir.join(RECORD).display()
                ))
            })?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Record::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(Kept {
            dir,
            record,
            _held: held,
        })
    }

    fn path(&self) -> PathBuf {
        self.dir.join(RECORD)
    }

    fn root(&self, lock: &str, output: &str) -> PathBuf {
        let name = Path::new(output).file_name().unwrap_or(output.as_ref());
        self.dir.join(lock).join(name)
    }

    /// written beside and renamed over, so a reader never sees half a record.
    fn save(&self) -> Result<(), KeepError> {
        let partial = self.dir.join(format!("{RECORD}.partial"));
        fs::write(&partial, self.record.render())?;
        fs::rename(&partial, self.path())?;
        Ok(())
    }

    /// drops a kept row's root and marks it let go. a root already gone, or a deriver's row, which
    /// has none of its own, is let go the same way.
    fn release(&mut self, index: usize) -> Result<(), KeepError> {
        let row = &mut self.record.rows[index];
        if row.path == row.rooted_by {
            let root = self.dir.join(&row.lock).join(
                Path::new(&row.path)
                    .file_name()
                    .unwrap_or(row.path.as_ref()),
            );
            match fs::remove_file(&root) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                _ => {}
            }
            // a lock's directory goes with its last root. one that still holds a root stays.
            let _ = fs::remove_dir(self.dir.join(&row.lock));
        }
        row.state = State::Released;
        Ok(())
    }

    /// forgets the let-go rows whose paths the store no longer has, since the store-delete tool
    /// freed them.
    fn forget_freed(&mut self, tools: &Tools) -> Result<(), KeepError> {
        let released: Vec<&str> = self
            .record
            .rows
            .iter()
            .filter(|row| row.state == State::Released)
            .map(|row| row.path.as_str())
            .collect();
        let invalid = invalid(tools, &released)?;
        self.record
            .rows
            .retain(|row| row.state == State::Kept || !invalid.contains(&row.path));
        Ok(())
    }
}

/// one dependency build, as the flake's `gate-dependencies` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Build {
    out: String,
    drv: String,
}

/// keeps the dependency builds of the green gate just run over `tree`, the checkout it ran in,
/// and lets go of every set whose lock no branch has. returns the lines the gate prints.
pub(crate) fn after_green(tools: &Tools, tree: &Path) -> Result<Vec<String>, KeepError> {
    let main = main_checkout(tools, tree)?;
    let lock = run(git(tools, tree).args(["hash-object", "Cargo.lock"]))?
        .trim()
        .to_owned();
    let branch = run(git(tools, tree).args(["symbolic-ref", "--short", "-q", "HEAD"]))
        .map_or_else(|_| DETACHED.to_owned(), |name| name.trim().to_owned());
    let mut live = live_locks(tools, tree)?;
    live.insert(lock.clone());
    let builds = dependency_builds(tools, tree)?;
    let derivers_live = keeps_derivations(tools)?;

    let mut kept = Kept::open(&main)?;
    kept.forget_freed(tools)?;
    let mut lines = Vec::new();
    let mut released = Vec::new();
    for index in 0..kept.record.rows.len() {
        let row = &kept.record.rows[index];
        if row.state == State::Kept && !live.contains(&row.lock) {
            released.push(row.path.clone());
            kept.release(index)?;
        }
    }

    let outputs: Vec<&str> = builds.iter().map(|b| b.out.as_str()).collect();
    let missing = invalid(tools, &outputs)?;
    // two checks can start from one dependency build, whose paths the store holds once.
    let mut seen = BTreeSet::new();
    let mut set: Vec<(String, String)> = Vec::new();
    for build in builds.iter().filter(|b| !missing.contains(&b.out)) {
        for path in std::iter::once(&build.out).chain(derivers_live.then_some(&build.drv)) {
            if seen.insert(path) {
                set.push((path.clone(), build.out.clone()));
            }
        }
    }
    let paths: Vec<&str> = set.iter().map(|(path, _)| path.as_str()).collect();
    let sizes = sizes(tools, &paths)?;
    let size: u64 = sizes.iter().sum();
    let others = kept.record.kept_bytes(|l| l != lock);

    if set.is_empty() {
        lines.push(
            "gate: no dependency build is in the store, so none is kept; a gate whose checks \
             came whole from a cache built none"
                .to_owned(),
        );
    } else if others + size > CAP {
        lines.push(format!(
            "gate: keeping lock {}'s dependency builds, {}, would take {} to {}, past its cap of \
             {}, so none is kept and the run's own cleanup frees them",
            short(&lock),
            bytes(size),
            kept.path().display(),
            bytes(others + size),
            bytes(CAP)
        ));
    } else {
        let wanted: BTreeSet<&str> = paths.iter().copied().collect();
        for index in 0..kept.record.rows.len() {
            let row = &kept.record.rows[index];
            if row.state == State::Kept && row.lock == lock && !wanted.contains(row.path.as_str()) {
                released.push(row.path.clone());
                kept.release(index)?;
            }
        }
        fs::create_dir_all(kept.dir.join(&lock))?;
        for ((path, rooted_by), bytes) in set.iter().zip(&sizes) {
            if path == rooted_by {
                add_root(tools, &kept.root(&lock, path), path)?;
            }
            let row = Row {
                state: State::Kept,
                bytes: *bytes,
                lock: lock.clone(),
                branch: branch.clone(),
                path: path.clone(),
                rooted_by: rooted_by.clone(),
            };
            match kept.record.rows.iter_mut().find(|r| r.path == row.path) {
                Some(existing) => *existing = row,
                None => kept.record.rows.push(row),
            }
        }
        let total = kept.record.kept_bytes(|_| true);
        lines.push(format!(
            "gate: kept {} dependency build path(s) for lock {} on {branch}, {}; {} holds {} for \
             {} lock(s), against a cap of {}",
            set.len(),
            short(&lock),
            bytes(size),
            kept.path().display(),
            bytes(total),
            kept.record.locks().len(),
            bytes(CAP)
        ));
        lines.push(held_line(tools, &kept.record)?);
    }
    kept.save()?;

    for path in &released {
        lines.push(format!(
            "gate: let go of {path}: no branch has its lock, or this lock's builds replace it"
        ));
    }
    let waiting = kept
        .record
        .rows
        .iter()
        .filter(|row| row.state == State::Released)
        .count();
    if waiting > 0 {
        lines.push(format!(
            "gate: {waiting} path(s) let go wait to be freed: `nix run .#gate released` lists \
             them for the store-delete tool"
        ));
    }
    Ok(lines)
}

/// what the kept paths' closures hold besides them, which other roots may hold as well.
fn held_line(tools: &Tools, record: &Record) -> Result<String, KeepError> {
    let kept: BTreeSet<&str> = record
        .rows
        .iter()
        .filter(|row| row.state == State::Kept)
        .map(|row| row.path.as_str())
        .collect();
    let roots: Vec<&str> = kept.iter().copied().collect();
    let closure = run(nix_store(tools)
        .args(["--query", "--requisites"])
        .args(&roots))?;
    let held: Vec<&str> = closure
        .lines()
        .filter(|path| !kept.contains(path))
        .collect();
    let size: u64 = sizes(tools, &held)?.iter().sum();
    Ok(format!(
        "gate: their closures hold {} more path(s), {}, which other roots may hold too",
        held.len(),
        bytes(size)
    ))
}

/// `gate release` and `gate released`. gives the paths let go, one a line, for the store-delete
/// tool.
pub(crate) fn release(tools: &Tools, tree: &Path, what: Release) -> Result<String, KeepError> {
    let main = main_checkout(tools, tree)?;
    let mut kept = Kept::open(&main)?;
    kept.forget_freed(tools)?;
    if what == Release::Everything {
        for index in 0..kept.record.rows.len() {
            if kept.record.rows[index].state == State::Kept {
                kept.release(index)?;
            }
        }
    }
    kept.save()?;
    Ok(kept
        .record
        .rows
        .iter()
        .filter(|row| row.state == State::Released)
        .map(|row| format!("{}\n", row.path))
        .collect())
}

/// the checkout every worktree shares, where the keep lives whichever worktree ran the gate.
fn main_checkout(tools: &Tools, tree: &Path) -> Result<PathBuf, KeepError> {
    let common =
        run(git(tools, tree).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
    Path::new(common.trim())
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| KeepError(format!("Git's common directory {common} has no parent")))
}

/// `Cargo.lock`'s blob hash on every local branch that has one.
fn live_locks(tools: &Tools, tree: &Path) -> Result<BTreeSet<String>, KeepError> {
    let refs = run(git(tools, tree).args(["for-each-ref", "--format=%(refname)", "refs/heads"]))?;
    let asked: String = refs
        .lines()
        .map(|name| format!("{name}:Cargo.lock\n"))
        .collect();
    let mut command = git(tools, tree);
    command.args(["cat-file", "--batch-check"]);
    let answers = run_with_input(&mut command, &asked)?;
    // a branch without the file answers `<ref>:Cargo.lock missing`.
    Ok(answers
        .lines()
        .filter_map(
            |line| match line.split_whitespace().collect::<Vec<_>>()[..] {
                [hash, "blob", _] => Some(hash.to_owned()),
                _ => None,
            },
        )
        .collect())
}

fn dependency_builds(tools: &Tools, tree: &Path) -> Result<Vec<Build>, KeepError> {
    let mut installable = tree.as_os_str().to_owned();
    installable.push("#gate-dependencies");
    let listing = run(Command::new(&tools.nix)
        .args(["eval", "--raw"])
        .arg(installable)
        .args(["--apply", LISTING]))?;
    listing
        .lines()
        .map(|line| match line.split_whitespace().collect::<Vec<_>>()[..] {
            [_, out, drv] => Ok(Build {
                out: out.to_owned(),
                drv: drv.to_owned(),
            }),
            _ => Err(KeepError(format!(
                "the flake's gate-dependencies listed `{line}`, not a name, an output and a derivation"
            ))),
        })
        .collect()
}

/// whether the store keeps a live output's derivation live too. that's Lix 2.95's
/// `keep-derivations`, read in `libstore/gc.cc` at that tag. with it on, a deriver is held by its
/// output's root.
fn keeps_derivations(tools: &Tools) -> Result<bool, KeepError> {
    let value = run(Command::new(&tools.nix).args(["config", "show", "keep-derivations"]))?;
    match value.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(KeepError(format!(
            "`nix config show keep-derivations` said `{other}`, not true or false"
        ))),
    }
}

fn invalid(tools: &Tools, paths: &[&str]) -> Result<BTreeSet<String>, KeepError> {
    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }
    let listed = run(nix_store(tools)
        .args(["--check-validity", "--print-invalid"])
        .args(paths))?;
    Ok(listed.lines().map(str::to_owned).collect())
}

/// each path's NAR size, in the order given.
fn sizes(tools: &Tools, paths: &[&str]) -> Result<Vec<u64>, KeepError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let listed = run(nix_store(tools).args(["--query", "--size"]).args(paths))?;
    let sizes: Vec<u64> = listed
        .lines()
        .map(|line| {
            line.trim()
                .parse()
                .map_err(|_| KeepError(format!("`nix-store --query --size` printed `{line}`")))
        })
        .collect::<Result<_, _>>()?;
    if sizes.len() != paths.len() {
        return Err(KeepError(format!(
            "`nix-store --query --size` gave {} sizes for {} paths",
            sizes.len(),
            paths.len()
        )));
    }
    Ok(sizes)
}

/// an indirect root. the store registers `root`, which points at `path`, so deleting `root` lets
/// `path` go. realising a path that's already valid builds nothing.
fn add_root(tools: &Tools, root: &Path, path: &str) -> Result<(), KeepError> {
    run(nix_store(tools)
        .arg("--add-root")
        .arg(root)
        .args(["--realise", path]))?;
    Ok(())
}

fn git(tools: &Tools, tree: &Path) -> Command {
    let mut command = Command::new(&tools.git);
    command.arg("-C").arg(tree);
    command
}

pub(crate) fn nix_store(tools: &Tools) -> Command {
    Command::new(&tools.nix_store)
}

pub(crate) fn run(command: &mut Command) -> Result<String, KeepError> {
    run_with_input(command, "")
}

fn run_with_input(command: &mut Command, input: &str) -> Result<String, KeepError> {
    let shown = format!("{command:?}");
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| KeepError(format!("starting {shown}: {error}")))?;
    let mut stdin = child.stdin.take().expect("stdin is piped above");
    // a program that exits without reading its input closes the pipe. its status says why.
    let _ = stdin.write_all(input.as_bytes());
    drop(stdin);
    let output = child
        .wait_with_output()
        .map_err(|error| KeepError(format!("running {shown}: {error}")))?;
    if !output.status.success() {
        return Err(KeepError(format!(
            "{shown} failed, {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| KeepError(format!("{shown} printed something that isn't UTF-8")))
}

fn short(lock: &str) -> &str {
    lock.get(..12).unwrap_or(lock)
}

fn bytes(count: u64) -> String {
    format!("{count} bytes ({:.2} GB)", count as f64 / 1e9)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// a scratch main checkout whose branches carry the given locks, with stand-ins for `nix` and
    /// `nix-store`. the stand-ins answer from files in `state`, which hold the builds, which paths
    /// are valid, their sizes, and what closures hold besides their roots. a root is a symlink, as
    /// an indirect one is.
    struct Scratch {
        _dir: tempfile::TempDir,
        repo: PathBuf,
        state: PathBuf,
        tools: Tools,
    }

    fn git_in(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn executable(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    impl Scratch {
        /// the tree's branch is `main`, with `lock` as its `Cargo.lock`. each of `others` is a
        /// branch of its own with that text as its lock.
        fn new(lock: &str, others: &[(&str, &str)]) -> Scratch {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("repo");
            let state = dir.path().join("state");
            fs::create_dir_all(&repo).unwrap();
            fs::create_dir_all(&state).unwrap();
            git_in(&repo, &["init", "-q", "-b", "main"]);
            for (branch, text) in others {
                git_in(&repo, &["checkout", "-q", "-B", branch]);
                fs::write(repo.join("Cargo.lock"), text).unwrap();
                git_in(&repo, &["add", "Cargo.lock"]);
                git_in(&repo, &["commit", "-q", "-m", branch]);
            }
            if !others.is_empty() {
                git_in(&repo, &["checkout", "-q", "--orphan", "main"]);
            }
            fs::write(repo.join("Cargo.lock"), lock).unwrap();
            git_in(&repo, &["add", "Cargo.lock"]);
            git_in(&repo, &["commit", "-q", "-m", "main"]);
            for name in ["builds", "valid", "sizes", "held"] {
                fs::write(state.join(name), "").unwrap();
            }
            fs::write(state.join("keep-derivations"), "true\n").unwrap();
            let s = state.display();
            let nix = dir.path().join("nix");
            executable(
                &nix,
                &format!(
                    "#!/bin/sh\ncase \"$1\" in\n\
                     eval) cat {s}/builds ;;\n\
                     config) cat {s}/keep-derivations ;;\n\
                     *) exit 9 ;;\nesac\n"
                ),
            );
            let nix_store = dir.path().join("nix-store");
            executable(
                &nix_store,
                &format!(
                    "#!/bin/sh\ncase \"$1 $2\" in\n\
                     '--check-validity --print-invalid') shift 2\n\
                       for p; do grep -qxF \"$p\" {s}/valid || echo \"$p\"; done ;;\n\
                     '--query --size') shift 2\n\
                       for p; do awk -v p=\"$p\" '$1 == p {{ print $2 }}' {s}/sizes; done ;;\n\
                     '--query --requisites') shift 2\n\
                       for p; do echo \"$p\"; done; cat {s}/held ;;\n\
                     '--add-root '*) ln -s \"$4\" \"$2\" && echo \"$2\" ;;\n\
                     *) exit 9 ;;\nesac\n"
                ),
            );
            Scratch {
                tools: Tools {
                    nix: nix.into(),
                    nix_store: nix_store.into(),
                    git: "git".into(),
                },
                _dir: dir,
                repo,
                state,
            }
        }

        /// three builds named after `tag`, valid, each output and derivation `size` bytes.
        fn builds(&self, tag: &str, size: u64) -> Vec<String> {
            let mut paths = Vec::new();
            let mut listing = String::new();
            for name in ["shikumi-binaries", "clippy", "nextest"] {
                let out = format!("/nix/store/{tag}{name}-dependencies");
                let drv = format!("{out}.drv");
                listing += &format!("{name} {out} {drv}\n");
                paths.extend([out, drv]);
            }
            fs::write(self.state.join("builds"), listing).unwrap();
            self.valid(&paths, size);
            paths
        }

        fn valid(&self, paths: &[String], size: u64) {
            let append = |name: &str, text: String| {
                let mut all = fs::read_to_string(self.state.join(name)).unwrap();
                all += &text;
                fs::write(self.state.join(name), all).unwrap();
            };
            for path in paths {
                append("valid", format!("{path}\n"));
                append("sizes", format!("{path} {size}\n"));
            }
        }

        fn lock(&self) -> String {
            git_in(&self.repo, &["hash-object", "Cargo.lock"])
        }

        fn kept(&self) -> PathBuf {
            self.repo.join(KEPT)
        }

        fn record(&self) -> Record {
            Record::parse(&fs::read_to_string(self.kept().join(RECORD)).unwrap()).unwrap()
        }

        fn seed(&self, record: &Record) {
            fs::create_dir_all(self.kept()).unwrap();
            fs::write(self.kept().join(RECORD), record.render()).unwrap();
        }
    }

    fn kept_rows(paths: &[String], bytes: u64, lock: &str, branch: &str) -> Vec<Row> {
        paths
            .iter()
            .map(|path| Row {
                state: State::Kept,
                bytes,
                lock: lock.to_owned(),
                branch: branch.to_owned(),
                path: path.clone(),
                rooted_by: path.trim_end_matches(".drv").to_owned(),
            })
            .collect()
    }

    // the second gate under one lock compiles no dependency because the first kept its builds.
    // each output is rooted under the lock, and the record names every kept path with its size,
    // its lock and its branch.
    #[test]
    fn a_green_gate_keeps_its_dependency_builds_under_its_lock() {
        let scratch = Scratch::new("lock one\n", &[]);
        let paths = scratch.builds("a", 100);
        let lines = after_green(&scratch.tools, &scratch.repo).unwrap();
        let lock = scratch.lock();
        assert_eq!(scratch.record().rows, kept_rows(&paths, 100, &lock, "main"));
        for out in paths.iter().filter(|p| !p.ends_with(".drv")) {
            let root = scratch
                .kept()
                .join(&lock)
                .join(Path::new(out).file_name().unwrap());
            assert_eq!(
                fs::read_link(&root).unwrap(),
                Path::new(out),
                "no root at {root:?}"
            );
        }
        assert!(
            lines
                .iter()
                .any(|l| l.contains("kept 6 dependency build path(s)")
                    && l.contains("holds 600 bytes")),
            "the report doesn't state the record's total: {lines:?}"
        );
    }

    // with `keep-derivations` off, a deriver isn't held by its output's root, so it isn't kept.
    #[test]
    fn a_store_that_drops_derivations_keeps_outputs_alone() {
        let scratch = Scratch::new("lock one\n", &[]);
        let paths = scratch.builds("a", 100);
        fs::write(scratch.state.join("keep-derivations"), "false\n").unwrap();
        after_green(&scratch.tools, &scratch.repo).unwrap();
        let outputs: Vec<String> = paths.into_iter().filter(|p| !p.ends_with(".drv")).collect();
        assert_eq!(
            scratch.record().rows,
            kept_rows(&outputs, 100, &scratch.lock(), "main")
        );
    }

    // a set kept for a lock no branch has any more is let go. its roots go, its rows say so,
    // and the gate's report names each path and how to free it.
    #[test]
    fn a_lock_no_branch_has_lets_its_set_go() {
        let scratch = Scratch::new("lock two\n", &[]);
        let old = ["/nix/store/oldx-dependencies".to_owned()];
        scratch.valid(&old, 50);
        scratch.seed(&Record {
            rows: kept_rows(&old, 50, "0123456789abcdef", "gone"),
        });
        let old_root = scratch.kept().join("0123456789abcdef/oldx-dependencies");
        fs::create_dir_all(old_root.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&old[0], &old_root).unwrap();
        scratch.builds("b", 100);

        let lines = after_green(&scratch.tools, &scratch.repo).unwrap();
        assert!(
            fs::symlink_metadata(&old_root).is_err(),
            "the old root stays"
        );
        let row = scratch
            .record()
            .rows
            .into_iter()
            .find(|r| r.path == old[0])
            .unwrap();
        assert_eq!(row.state, State::Released);
        assert!(lines.iter().any(|l| l.contains(&old[0])), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("gate released")),
            "{lines:?}"
        );
        assert_eq!(
            release(&scratch.tools, &scratch.repo, Release::Released).unwrap(),
            format!("{}\n", old[0])
        );
    }

    // two checks can start from one dependency build. it's one path in the store, so it counts once
    // against the cap, and is rooted and recorded once. the set here fits only counted so.
    #[test]
    fn a_dependency_build_two_checks_share_counts_once() {
        const EACH: u64 = CAP / 4;
        let scratch = Scratch::new("lock one\n", &[]);
        let out = "/nix/store/sharedx-dependencies".to_owned();
        let paths = [out.clone(), format!("{out}.drv")];
        let listing: String = ["clippy", "nextest", "binaries"]
            .iter()
            .map(|name| format!("{name} {} {}\n", paths[0], paths[1]))
            .collect();
        fs::write(scratch.state.join("builds"), listing).unwrap();
        scratch.valid(&paths, EACH);

        let lines = after_green(&scratch.tools, &scratch.repo).unwrap();
        assert!(
            lines.iter().any(|l| {
                l.contains("kept 2 dependency build path(s)") && l.contains(&bytes(2 * EACH))
            }),
            "{lines:?}"
        );
        assert_eq!(
            scratch.record().rows,
            kept_rows(&paths, EACH, &scratch.lock(), "main")
        );
    }

    // a set that would take the record past its cap isn't kept, and the record stays as it was.
    #[test]
    fn the_cap_refuses_to_keep() {
        let scratch = Scratch::new("lock one\n", &[("other", "lock other\n")]);
        let other_lock = git_in(&scratch.repo, &["rev-parse", "other:Cargo.lock"]);
        let other = ["/nix/store/otherx-dependencies".to_owned()];
        scratch.valid(&other, 1_900_000_000);
        let before = Record {
            rows: kept_rows(&other, 1_900_000_000, &other_lock, "other"),
        };
        scratch.seed(&before);
        scratch.builds("c", 20_000_000);

        let lines = after_green(&scratch.tools, &scratch.repo).unwrap();
        assert_eq!(scratch.record(), before);
        assert!(
            !scratch.kept().join(scratch.lock()).exists(),
            "a root was made"
        );
        assert!(
            lines.iter().any(|l| l.contains("past its cap")),
            "the refusal isn't said: {lines:?}"
        );
    }

    // `gate release` lets every kept set go and lists every path, and a path the store no longer
    // has leaves the record.
    #[test]
    fn release_lets_everything_go_and_forgets_what_was_freed() {
        let scratch = Scratch::new("lock one\n", &[]);
        let paths = scratch.builds("d", 100);
        after_green(&scratch.tools, &scratch.repo).unwrap();
        let listed = release(&scratch.tools, &scratch.repo, Release::Everything).unwrap();
        assert_eq!(listed.lines().collect::<Vec<_>>(), paths);
        assert!(
            !scratch.kept().join(scratch.lock()).exists(),
            "a root stays"
        );
        fs::write(scratch.state.join("valid"), "").unwrap();
        assert_eq!(
            release(&scratch.tools, &scratch.repo, Release::Released).unwrap(),
            ""
        );
        assert!(scratch.record().rows.is_empty());
    }

    #[test]
    fn a_record_reads_back_and_refuses_a_bad_line() {
        let record = Record {
            rows: kept_rows(&["/nix/store/x-y".to_owned()], 7, "abc", "main"),
        };
        assert_eq!(Record::parse(&record.render()).unwrap(), record);
        assert!(Record::parse(&format!("{HEADER}\nkept 7 abc\n")).is_err());
        assert!(Record::parse("another format\n").is_err());
    }

    #[test]
    fn only_the_release_words_are_the_gate_s_own() {
        assert_eq!(
            Release::named(OsStr::new("release")),
            Some(Release::Everything)
        );
        assert_eq!(
            Release::named(OsStr::new("released")),
            Some(Release::Released)
        );
        assert_eq!(Release::named(OsStr::new("--keep-going")), None);
    }
}
