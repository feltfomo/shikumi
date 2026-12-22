//! asking Cargo and rustc what a workspace's plan is, and the plan cache that answers in their
//! place when nothing they'd read has changed. an entry keeps what they printed beside the key it
//! holds for, which `key` makes from the read set `discover` finds. where an entry lives, why a
//! hit is sound and what one costs are in docs/architecture/rust-backend.md, under The plan cache.

mod discover;
mod key;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use shikumi_derivation::StoreDir;
use shikumi_trace::{Release, SpanId, Step, Trace};

use crate::{Host, RustError, Selection, Toolchain, lock, metadata, unit_graph};

pub use key::{InputKind, Unkeyed};

/// where and with what environment a build runs. every process planning runs gets it, and the key
/// holds it. it's the one input planning reads the caller's environment from.
#[derive(Debug, Clone)]
pub struct Caller {
    cwd: PathBuf,
    environment: Vec<(OsString, OsString)>,
    /// the running program's file, which the key holds by its stat.
    program: Option<PathBuf>,
}

impl Caller {
    /// this process's working directory, environment and program.
    pub fn current() -> Result<Self, RustError> {
        Ok(Self {
            cwd: std::env::current_dir().map_err(RustError::io(Path::new(".")))?,
            environment: std::env::vars_os().collect(),
            program: std::env::current_exe().ok(),
        })
    }

    /// the same caller working in `cwd`, which is where Cargo looks for its configs from, as a
    /// user runs a build from the worktree it builds.
    pub fn at(mut self, cwd: &Path) -> Self {
        self.cwd = cwd.to_owned();
        self
    }

    /// the same caller with `name` set to `value` in its environment, in place of any value it
    /// had, as a test gives planning a Cargo home of its own without touching the process's.
    pub fn with_variable(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        let name = name.into();
        self.environment.retain(|(set, _)| *set != name);
        self.environment.push((name, value.into()));
        self
    }

    /// a command that runs `program` where the caller is, with the caller's environment and
    /// nothing on its standard input.
    pub(crate) fn command(&self, program: &Path) -> std::process::Command {
        let mut command = shikumi_descriptors::command(program);
        command
            .env_clear()
            .envs(self.environment.iter().map(|(name, value)| (name, value)))
            .current_dir(&self.cwd)
            .stdin(std::process::Stdio::null());
        command
    }
}

/// what Cargo and the compiler say of a workspace, which needs no store, so a command can ask it
/// while it connects.
#[derive(Debug)]
pub(crate) struct Asked {
    pub(crate) host: Host,
    pub(crate) metadata: metadata::Metadata,
    pub(crate) graph: unit_graph::UnitGraph,
    pub(crate) lock: lock::Lock,
    /// what each workspace member's manifest gives its units, by package id.
    pub(crate) members: BTreeMap<String, crate::manifests::Member>,
}

/// how a build's plan was come by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Planned {
    /// from the plan cache, so neither Cargo nor rustc ran.
    Cached,
    /// from Cargo and rustc: why the cache couldn't answer, and why their answer wasn't kept, if
    /// it wasn't.
    Asked {
        missed: Missed,
        unkept: Option<Unkeyed>,
    },
    /// from Cargo and rustc, with nothing kept or looked up, since the key can't account for
    /// what they'd read.
    Unkeyed(Unkeyed),
}

/// why the cache couldn't answer a plan the key accounts for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missed {
    /// there's no entry.
    Empty,
    /// the entry doesn't read as this format.
    Unread,
    /// an input of this kind changed.
    Changed(InputKind),
}

impl std::fmt::Display for Missed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("nothing was cached"),
            Self::Unread => f.write_str("the cached plan doesn't read as this Shikumi's"),
            Self::Changed(kind) => write!(f, "an input changed: {}", kind.meaning()),
        }
    }
}

/// the entry's format, which only this one reads. any change to what an entry holds or how its
/// key is made changes it.
const FORMAT: u32 = 5;

/// an entry's first line: its format, and how many bytes each section after the line holds. the
/// sections are the key, what was [`Told`], the metadata and the unit graph, in that order. an
/// entry is about as large as a workspace's metadata and graph, so they're kept apart, as Cargo
/// printed them, and each is read without scanning the others.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: u32,
    sections: [usize; 4],
}

/// what an entry's key holds: the question it answers and every read the answer rests on.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Keyed {
    question: Vec<key::Input>,
    reads: Vec<key::Input>,
}

/// what the planning processes printed, kept as they printed it. a cached plan and a fresh one
/// are both read from it by [`read`].
#[derive(Debug)]
struct Printed {
    told: Told,
    metadata: Box<RawValue>,
    graph: Box<RawValue>,
}

/// what was printed beside Cargo's two documents, and what was read from the members' manifests.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Told {
    rustc: crate::Probed,
    lock: String,
    /// what each workspace member's manifest gives its units, by package id, since nothing Cargo
    /// prints carries it.
    members: BTreeMap<String, crate::manifests::Member>,
}

/// the part of what was printed that didn't read.
enum Unreadable {
    /// the unit graph, with why, which a fresh plan names with the Cargo that printed it.
    Graph(String),
    Other(RustError),
}

impl Printed {
    fn read(&self) -> Result<Asked, Unreadable> {
        read(
            &self.told,
            self.metadata.get().as_bytes(),
            self.graph.get().as_bytes(),
        )
    }
}

/// the plan in what was told and printed. the metadata and the graph are a large workspace's
/// largest parts, so they're parsed side by side on the pool, beside the rest.
fn read(told: &Told, metadata: &[u8], graph: &[u8]) -> Result<Asked, Unreadable> {
    use shikumi_parallel::rayon;
    let ((host, lock), (metadata, graph)) = rayon::join(
        || {
            (
                Host::read(told.rustc.clone()),
                lock::Lock::parse(&told.lock),
            )
        },
        || rayon::join(|| metadata::parse(metadata), || unit_graph::parse(graph)),
    );
    Ok(Asked {
        host: host.map_err(Unreadable::Other)?,
        metadata: metadata.map_err(Unreadable::Other)?,
        graph: graph.map_err(Unreadable::Graph)?,
        lock: lock.map_err(Unreadable::Other)?,
        members: told.members.clone(),
    })
}

/// an entry's sections after its header line, if its format is this one's and the lengths add up.
fn sections(bytes: &[u8]) -> Option<[&[u8]; 4]> {
    let line = bytes.iter().position(|&byte| byte == b'\n')?;
    let header: Header = serde_json::from_slice(&bytes[..line]).ok()?;
    let mut rest = &bytes[line + 1..];
    if header.format != FORMAT || header.sections.iter().sum::<usize>() != rest.len() {
        return None;
    }
    Some(header.sections.map(|length| {
        let (section, after) = rest.split_at(length);
        rest = after;
        section
    }))
}

/// where the plan for `selection` of `manifest` is kept.
fn entry_path(manifest: &Path, selection: Selection) -> PathBuf {
    shikumi_outputs::worktree_dir(manifest.parent().unwrap_or(Path::new("/")))
        .join("plans")
        .join(format!("{selection}.json"))
}

/// the plan of `manifest` for `selection`. it's from the cache when its key holds, otherwise asked
/// of Cargo and rustc and kept when it can be keyed. checking the cache is one planning span in
/// `trace`, released by the command's start, and asking Cargo another, released by the check. the
/// span that ended planning comes back with the plan.
pub(crate) async fn ask(
    dir: &StoreDir,
    toolchain: &Toolchain,
    manifest: &Path,
    selection: Selection,
    caller: &Caller,
    trace: &Trace,
) -> Result<(Asked, Planned, Option<SpanId>), RustError> {
    let checking = trace.now();
    let absolute = shikumi_rust_builder::normalize(&caller.cwd.join(manifest));
    let path = entry_path(&absolute, selection);
    let looked = {
        let (dir, toolchain, caller, path, absolute) = (
            dir.clone(),
            toolchain.clone(),
            caller.clone(),
            path.clone(),
            absolute.clone(),
        );
        shikumi_parallel::run(move || {
            let question = key::question(&caller, &dir, &toolchain, selection, &absolute)?;
            Ok(check(&path, &question).map_err(|missed| (missed, question)))
        })
        .await
    };
    let checked = trace.record(
        Step::Planning,
        None,
        &[Release::Start],
        checking,
        trace.now(),
    );
    let (missed_as, question) = match looked {
        Ok(Ok(asked)) => return Ok((asked, Planned::Cached, checked)),
        Ok(Err(miss)) => miss,
        Err(unkeyed) => {
            let asking = trace.now();
            shikumi_parallel::blocking(move || {
                let _ = std::fs::remove_file(&path);
            })
            .await;
            let (_, asked) = fresh(dir, toolchain, manifest, selection, caller).await?;
            let asked_span = trace.record(
                Step::Planning,
                None,
                &[Release::after(checked)],
                asking,
                trace.now(),
            );
            return Ok((asked, Planned::Unkeyed(unkeyed), asked_span));
        }
    };
    let asking = trace.now();
    // the read set is seen before the processes start, so what's kept is what they read, and
    // seen again once they're done, so a read that changed while they ran isn't kept.
    let before = {
        let (path, caller, absolute) = (path.clone(), caller.clone(), absolute.clone());
        shikumi_parallel::run(move || {
            let began = begin(&path)?;
            let reads = discover::discover(&caller, &absolute)?;
            Ok((began, reads))
        })
        .await
    };
    let (printed, asked) = fresh(dir, toolchain, manifest, selection, caller).await?;
    let (asked, kept) = match before {
        Ok((began, reads)) => {
            // the read set's cover walks every package the metadata names, so it's worked out on
            // the pool, not on the runtime's thread.
            let covering = shikumi_parallel::run(move || {
                let covered = discover::covered(&reads, &asked.metadata);
                (asked, reads, covered)
            });
            let (asked, reads, covered) = covering.await;
            let kept = shikumi_parallel::run(move || {
                keep(&path, began, question, reads, covered, printed)
            })
            .await;
            (asked, kept)
        }
        Err(unkeyed) => (asked, Err(unkeyed)),
    };
    let asked_span = trace.record(
        Step::Planning,
        None,
        &[Release::after(checked)],
        asking,
        trace.now(),
    );
    Ok((
        asked,
        Planned::Asked {
            missed: missed_as,
            unkept: kept.err(),
        },
        asked_span,
    ))
}

/// the cached plan at `path`, if its key holds for `question` and every read it names.
fn check(path: &Path, question: &[key::Input]) -> Result<Asked, Missed> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(Missed::Empty),
        Err(_) => return Err(Missed::Unread),
    };
    let [keyed, told, metadata, graph] = sections(&bytes).ok_or(Missed::Unread)?;
    let keyed: Keyed = serde_json::from_slice(keyed).map_err(|_| Missed::Unread)?;
    if let Some(changed) = first_different(&keyed.question, question) {
        return Err(Missed::Changed(changed));
    }
    if let Some(changed) = key::first_changed(&keyed.reads) {
        return Err(Missed::Changed(changed));
    }
    let told: Told = serde_json::from_slice(told).map_err(|_| Missed::Unread)?;
    read(&told, metadata, graph).map_err(|_| Missed::Unread)
}

/// the kind of the first question input that differs, or the question's first kind when one has
/// more inputs than the other.
fn first_different(kept: &[key::Input], asked: &[key::Input]) -> Option<InputKind> {
    kept.iter()
        .zip(asked)
        .find(|(kept, asked)| kept != asked)
        .map(|(kept, _)| kept.kind())
        .or_else(|| {
            (kept.len() != asked.len()).then(|| {
                kept.get(asked.len())
                    .or_else(|| asked.get(kept.len()))
                    .map_or(InputKind::Variable, key::Input::kind)
            })
        })
}

/// the time on the cache's file system's clock as reading starts, which every read's stat is
/// judged against. temporary files a killed build left beside the entry go first.
fn begin(path: &Path) -> Result<i128, Unkeyed> {
    let directory = path.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(directory)
        .and_then(|()| {
            shikumi_stat::sweep(path);
            shikumi_stat::clock(path)
        })
        .map_err(|error| Unkeyed::Unwritable(format!("{}: {error}", directory.display())))
}

/// writes the entry, if every read held while the processes ran and covers what they planned
/// from. otherwise it removes any entry there, since its key no longer holds either.
fn keep(
    path: &Path,
    began: i128,
    question: Vec<key::Input>,
    reads: Vec<key::Input>,
    covered: Result<(), Unkeyed>,
    printed: Printed,
) -> Result<(), Unkeyed> {
    let kept = covered
        .and_then(|()| key::settled(&reads, began))
        .and_then(|()| {
            let keyed = serde_json::to_vec(&Keyed { question, reads }).expect("a key serializes");
            let told = serde_json::to_vec(&printed.told).expect("what was told serializes");
            let (metadata, graph) = (
                printed.metadata.get().as_bytes(),
                printed.graph.get().as_bytes(),
            );
            let mut bytes = serde_json::to_vec(&Header {
                format: FORMAT,
                sections: [keyed.len(), told.len(), metadata.len(), graph.len()],
            })
            .expect("a header serializes");
            bytes.push(b'\n');
            for section in [&keyed[..], &told[..], metadata, graph] {
                bytes.extend_from_slice(section);
            }
            shikumi_stat::replace(path, &bytes)
                .map_err(|error| Unkeyed::Unwritable(format!("{}: {error}", path.display())))
        });
    if kept.is_err() {
        let _ = std::fs::remove_file(path);
    }
    kept
}

/// asks the toolchain's rustc about the host, and Cargo for the workspace's packages and the
/// selection's units, and reads its lock. it gives what they printed, and the plan read from it
/// as a cached one is.
async fn fresh(
    dir: &StoreDir,
    toolchain: &Toolchain,
    manifest: &Path,
    selection: Selection,
    caller: &Caller,
) -> Result<(Printed, Asked), RustError> {
    // Cargo's two are processes of their own that need nothing another says, so planning waits
    // for the slower rather than their sum. rustc's needs the configs' flags, and so the
    // workspace's root, which the metadata names.
    let (printed_metadata, printed_graph) = tokio::try_join!(
        metadata::run(&toolchain.cargo, manifest, caller),
        unit_graph::run(toolchain, dir, manifest, selection, caller),
    )?;
    let root = metadata::root(&printed_metadata)?;
    let configs = {
        let (cwd, repository) = (caller.cwd.clone(), crate::rustflags::repository(&root));
        let home = discover::cargo_home(caller).ok_or_else(|| {
            RustError::Workspace(
                "neither CARGO_HOME nor HOME is set, so Cargo's home can't be found".to_owned(),
            )
        })?;
        let environment: Vec<(String, String)> = caller
            .environment
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect();
        shikumi_parallel::blocking(move || {
            crate::rustflags::Configs::read(
                &cwd,
                &home,
                &repository,
                environment.iter().map(|(n, v)| (n.as_str(), v.as_str())),
            )
        })
        .await?
    };
    let rustc = Host::probe(dir, toolchain, caller, &configs).await?;
    let lock_path = root.join("Cargo.lock");
    let lock = shikumi_parallel::blocking({
        let lock_path = lock_path.clone();
        move || std::fs::read_to_string(lock_path)
    })
    .await
    .map_err(RustError::io(&lock_path))?;
    // checking and reading what Cargo printed walks every byte of it, megabytes for a large
    // workspace, so it runs on the data-parallel pool rather than holding the runtime's thread.
    let reading = shikumi_parallel::run(move || {
        let raw = |printed: Vec<u8>, what: &str| {
            String::from_utf8(printed)
                .ok()
                .and_then(|text| RawValue::from_string(text).ok())
                .ok_or_else(|| RustError::Tool {
                    tool: format!("cargo {what}"),
                    detail: "its output isn't JSON".to_owned(),
                })
        };
        let printed = Printed {
            told: Told {
                rustc,
                lock,
                members: BTreeMap::new(),
            },
            metadata: raw(printed_metadata, "metadata")?,
            graph: raw(printed_graph, "--unit-graph")?,
        };
        let read = printed.read();
        Ok::<_, RustError>((printed, read))
    });
    let (mut printed, read) = reading.await?;
    match read {
        Ok(mut asked) => {
            let read = {
                let members = members(&asked.metadata);
                let root = root.join("Cargo.toml");
                shikumi_parallel::run(move || crate::manifests::read(members, &root)).await?
            };
            printed.told.members = read.clone();
            asked.members = read;
            Ok((printed, asked))
        }
        Err(Unreadable::Graph(detail)) => {
            Err(unit_graph::failed(toolchain, selection, detail).await)
        }
        Err(Unreadable::Other(error)) => Err(error),
    }
}

/// each workspace member's package id and manifest.
fn members(metadata: &metadata::Metadata) -> Vec<(String, PathBuf)> {
    let members: std::collections::HashSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    metadata
        .packages
        .iter()
        .filter(|package| members.contains(package.id.as_str()))
        .map(|package| (package.id.clone(), package.manifest_path.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use shikumi_testing::{after, runtime};

    use super::*;

    /// a workspace of two members found by a glob, a config in its directory and one in Cargo's
    /// home, and a program file standing in for Shikumi's, under one temporary directory.
    struct World {
        directory: tempfile::TempDir,
        toolchain: Toolchain,
        caller: Caller,
    }

    const FILES: &[(&str, &str)] = &[
        (
            "ws/Cargo.toml",
            "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n",
        ),
        (
            "ws/crates/core/Cargo.toml",
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        ("ws/crates/core/src/lib.rs", ""),
        (
            "ws/crates/app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [features]\ndefault = []\nextra = []\n",
        ),
        ("ws/crates/app/src/lib.rs", ""),
        ("ws/crates/app/src/main.rs", "fn main() {}\n"),
        ("ws/.cargo/config.toml", "[net]\noffline = true\n"),
        ("home/config.toml", "[term]\nverbose = false\n"),
        ("program", "one"),
    ];

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// a cargo that runs the toolchain's own, after `before`, a shell command.
    fn wrapped(world: &World, name: &str, before: &str) -> Toolchain {
        let script = world.directory.path().join(name);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n{before}\nexec {} \"$@\"\n",
                world.toolchain.cargo.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Toolchain {
            cargo: script,
            ..world.toolchain.clone()
        }
    }

    impl World {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            for (path, text) in FILES {
                write(directory.path(), path, text);
            }
            let root = std::env::var_os(crate::TOOLCHAIN_VARIABLE)
                .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
            let toolchain = Toolchain::from_links(Path::new(&root), &StoreDir::default()).unwrap();
            let home = directory.path().join("home");
            let mut environment: Vec<(OsString, OsString)> = std::env::vars_os()
                .filter(|(name, _)| name != "CARGO_HOME")
                .collect();
            environment.push(("CARGO_HOME".into(), home.into()));
            let world = Self {
                caller: Caller {
                    cwd: directory.path().join("ws"),
                    environment,
                    program: Some(directory.path().join("program")),
                },
                directory,
                toolchain,
            };
            world.lock();
            world.settle();
            world
        }

        /// writes the workspace's lock afresh, as an edit to its members has Cargo do.
        fn lock(&self) {
            let status = std::process::Command::new(&self.toolchain.cargo)
                .args(["generate-lockfile", "--offline"])
                .env_clear()
                .envs(self.caller.environment.clone())
                .current_dir(&self.caller.cwd)
                .status()
                .unwrap();
            assert!(status.success(), "cargo couldn't lock the test's workspace");
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.directory.path().join(relative)
        }

        fn write(&self, path: &str, text: &str) {
            write(self.directory.path(), path, text);
        }

        /// waits until a file written now would take a time after everything written so far, so
        /// the next plan's reads were all settled before it began and its entry is kept.
        fn settle(&self) {
            let newest = self.path("settled");
            std::fs::write(&newest, []).unwrap();
            after(&newest, self.directory.path());
        }

        fn ask_with(
            &self,
            toolchain: &Toolchain,
            manifest: &str,
            selection: Selection,
            caller: &Caller,
        ) -> (Asked, Planned) {
            let (asked, planned, _) = runtime()
                .block_on(ask(
                    &StoreDir::default(),
                    toolchain,
                    &self.path(manifest),
                    selection,
                    caller,
                    &Trace::start(),
                ))
                .unwrap();
            (asked, planned)
        }

        fn ask(&self) -> (Asked, Planned) {
            self.ask_with(
                &self.toolchain,
                "ws/Cargo.toml",
                Selection::Tests,
                &self.caller,
            )
        }

        fn entry(&self) -> PathBuf {
            shikumi_outputs::worktree_dir(&self.path("ws")).join("plans/tests.json")
        }

        /// asks twice: Cargo, with what it said kept, then the cache.
        fn kept(&self) -> Asked {
            let (_, planned) = self.ask();
            assert!(
                matches!(planned, Planned::Asked { unkept: None, .. }),
                "the first plan wasn't kept: {planned:?}"
            );
            let (asked, planned) = self.ask();
            assert_eq!(planned, Planned::Cached);
            asked
        }
    }

    /// an edit to a world, by what it changes.
    type Edit = (&'static str, fn(&World));

    /// runs `case` for each of `cases` side by side, a thread each: every case makes a world of
    /// its own and spends most of its time waiting on cargo. a case that panics fails the test
    /// once every case has ended, its own message printed as it panicked.
    fn each<T: Sync>(cases: &[T], case: impl Fn(&T) + Sync) {
        std::thread::scope(|scope| {
            for item in cases {
                let case = &case;
                scope.spawn(move || case(item));
            }
        });
    }

    /// the units of a plan, by package, target, mode, features and dependencies, in order.
    fn units(asked: &Asked) -> Vec<String> {
        let mut units: Vec<String> = asked
            .graph
            .units
            .iter()
            .map(|unit| {
                let name = unit.pkg_id.rsplit('#').next().unwrap_or(&unit.pkg_id);
                let dependencies: Vec<&str> = unit
                    .dependencies
                    .iter()
                    .map(|dependency| dependency.extern_crate_name.as_str())
                    .collect();
                format!(
                    "{name} {} {:?} {:?} {dependencies:?}",
                    unit.target.name, unit.mode, unit.features
                )
            })
            .collect();
        units.sort();
        units
    }

    // the walk over the key: changing each kind of input re-plans. the match is exhaustive, so a
    // kind added to the key fails to build here until the walk changes it too, and the kept
    // entry is checked to hold every kind, so the fixture can't leave one out.
    #[test]
    fn changing_each_kind_of_input_re_plans() {
        each(InputKind::ALL, |&kind| {
            let world = World::new();
            world.kept();
            let bytes = std::fs::read(world.entry()).unwrap();
            let [keyed, ..] = sections(&bytes).expect("the kept entry reads as this format");
            let keyed: Keyed = serde_json::from_slice(keyed).unwrap();
            let held: Vec<InputKind> = keyed
                .question
                .iter()
                .chain(&keyed.reads)
                .map(key::Input::kind)
                .collect();
            assert!(held.contains(&kind), "the kept entry has no {kind} input");
            let mut toolchain = world.toolchain.clone();
            let mut manifest = "ws/Cargo.toml";
            let mut selection = Selection::Tests;
            let mut caller = world.caller.clone();
            match kind {
                InputKind::Executable => world.write("program", "two"),
                InputKind::Toolchain => toolchain = wrapped(&world, "cargo", ""),
                InputKind::Selection => selection = Selection::Default,
                InputKind::Manifest => manifest = "ws/crates/app/Cargo.toml",
                InputKind::Directory => caller.cwd = world.path("ws/crates"),
                InputKind::Variable => caller
                    .environment
                    .push(("CARGO_PROFILE_DEV_DEBUG".into(), "0".into())),
                InputKind::Content => {
                    world.write("ws/.cargo/config.toml", "[net]\noffline = false\n");
                }
                InputKind::Presence => world.write("ws/crates/core/build.rs", "fn main() {}\n"),
                InputKind::Listing => world.write("ws/crates/app/tests/more.rs", ""),
            }
            let (_, planned) = world.ask_with(&toolchain, manifest, selection, &caller);
            // a selection or a manifest of its own is an entry of its own.
            let expected = match kind {
                InputKind::Selection | InputKind::Manifest => Missed::Empty,
                kind => Missed::Changed(kind),
            };
            match planned {
                Planned::Asked { missed, .. } => assert_eq!(missed, expected, "{kind}"),
                Planned::Cached => panic!("changing the {kind} input didn't re-plan"),
                Planned::Unkeyed(why) => panic!("changing the {kind} input left it unkeyed: {why}"),
            }
        });
    }

    // each file and directory Cargo's planning reads, as its source says, re-plans when it
    // changes, wherever it is: above the workspace, in Cargo's home, in an included config, or a
    // target file Cargo finds by listing a directory.
    #[test]
    fn each_read_cargo_makes_re_plans_when_it_changes() {
        let edits: &[Edit] = &[
            ("a manifest above the workspace", |world| {
                world.write("Cargo.toml", "[package]\nname = \"above\"\n");
            }),
            ("Cargo's home config", |world| {
                world.write("home/config.toml", "[term]\nverbose = true\n");
            }),
            ("an included config", |world| {
                world.write("ws/.cargo/extra.toml", "[term]\nquiet = true\n");
                world.write(
                    "ws/.cargo/config.toml",
                    "include = [\"extra.toml\"]\n[net]\noffline = true\n",
                );
                world.settle();
                world.kept();
                world.write("ws/.cargo/extra.toml", "[term]\nquiet = false\n");
            }),
            ("a config in a directory the build runs below", |world| {
                world.write(".cargo/config.toml", "[term]\nquiet = true\n");
            }),
            ("a member a glob finds", |world| {
                world.write(
                    "ws/crates/third/Cargo.toml",
                    "[package]\nname = \"third\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
                );
                world.write("ws/crates/third/src/lib.rs", "");
                world.lock();
            }),
            ("a binary Cargo infers from src/bin", |world| {
                world.write("ws/crates/app/src/bin/tool.rs", "fn main() {}\n");
            }),
            ("a readme Cargo infers", |world| {
                world.write("ws/crates/app/README.md", "app\n");
            }),
            ("the lock", |world| {
                let lock = world.path("ws/Cargo.lock");
                let text = std::fs::read_to_string(&lock).unwrap();
                std::fs::write(lock, format!("{text}\n")).unwrap();
            }),
        ];
        each(edits, |(read, edit)| {
            let world = World::new();
            world.kept();
            edit(&world);
            let (_, planned) = world.ask();
            assert!(
                matches!(planned, Planned::Asked { .. }),
                "changing {read} didn't re-plan"
            );
        });
    }

    // a hit starts no process: the cargo here logs every run, and the second plan, from the
    // cache, adds nothing to the log.
    #[test]
    fn a_hit_starts_no_cargo() {
        let world = World::new();
        let log = world.path("runs");
        let toolchain = wrapped(&world, "logging", &format!("echo run >> {}", log.display()));
        let ask = || world.ask_with(&toolchain, "ws/Cargo.toml", Selection::Tests, &world.caller);
        let (_, planned) = ask();
        assert!(matches!(planned, Planned::Asked { unkept: None, .. }));
        let runs = std::fs::read_to_string(&log).unwrap().lines().count();
        assert!(runs > 0);
        let (_, planned) = ask();
        assert_eq!(planned, Planned::Cached);
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), runs);
    }

    // an edit that changes the unit graph re-plans and gives the units a plan from nothing
    // gives, which differ from the units before it: a stale hit would build the wrong set.
    #[test]
    fn an_edit_that_changes_the_graph_plans_the_units_cargo_would() {
        let edits: &[Edit] = &[
            ("a new test target", |world| {
                world.write("ws/crates/app/tests/more.rs", "");
            }),
            ("a feature change", |world| {
                world.write(
                    "ws/crates/app/Cargo.toml",
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                     [features]\ndefault = [\"extra\"]\nextra = []\n",
                );
            }),
            ("a new dependency and its lock", |world| {
                world.write(
                    "ws/crates/app/Cargo.toml",
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                     [features]\ndefault = []\nextra = []\n\n\
                     [dependencies]\ncore = { path = \"../core\" }\n",
                );
                world.lock();
            }),
        ];
        each(edits, |(edit_name, edit)| {
            let world = World::new();
            let before = units(&world.kept());
            edit(&world);
            let (asked, planned) = world.ask();
            assert!(
                matches!(planned, Planned::Asked { .. }),
                "{edit_name} didn't re-plan"
            );
            // the re-plan may have kept its own entry, or found its reads too new to keep one.
            let _ = std::fs::remove_file(world.entry());
            let (fresh, _) = world.ask();
            assert_eq!(units(&asked), units(&fresh), "{edit_name}");
            assert_ne!(units(&asked), before, "{edit_name} didn't change the units");
        });
    }

    // an input changed while Cargo reads it isn't kept: the cargo here edits the root manifest
    // as it starts, after the reads were first seen.
    #[test]
    fn an_input_changed_while_cargo_reads_it_is_not_kept() {
        let world = World::new();
        let manifest = world.path("ws/Cargo.toml");
        let toolchain = wrapped(
            &world,
            "editing",
            &format!("echo '# edited' >> {}", manifest.display()),
        );
        let (_, planned) =
            world.ask_with(&toolchain, "ws/Cargo.toml", Selection::Tests, &world.caller);
        assert_eq!(
            planned,
            Planned::Asked {
                missed: Missed::Empty,
                unkept: Some(Unkeyed::Changed)
            }
        );
        assert!(!world.entry().exists());
    }

    // an entry cut short, as a write that died part way would leave one if it weren't renamed
    // into place, and one of an older format, are misses, never hits.
    #[test]
    fn a_partial_or_older_entry_is_a_miss() {
        let world = World::new();
        world.kept();
        let entry = world.entry();
        let whole = std::fs::read(&entry).unwrap();
        std::fs::write(&entry, &whole[..whole.len() / 2]).unwrap();
        assert_eq!(
            world.ask().1,
            Planned::Asked {
                missed: Missed::Unread,
                unkept: None
            }
        );
        // the plan that missed kept a whole entry again, which is made older here.
        let bytes = std::fs::read(&entry).unwrap();
        let line = bytes.iter().position(|&byte| byte == b'\n').unwrap();
        let mut header: serde_json::Value = serde_json::from_slice(&bytes[..line]).unwrap();
        header["format"] = (FORMAT - 1).into();
        let mut older = serde_json::to_vec(&header).unwrap();
        older.extend_from_slice(&bytes[line..]);
        std::fs::write(&entry, older).unwrap();
        assert!(matches!(
            world.ask().1,
            Planned::Asked {
                missed: Missed::Unread,
                ..
            }
        ));
    }

    // what the key can't account for is planned every time and never kept, and the build says
    // why: here a config's path overrides, and a caller with no home for Cargo to look in.
    #[test]
    fn what_the_key_can_t_account_for_is_never_kept() {
        let world = World::new();
        world.write("ws/.cargo/config.toml", "paths = []\n");
        let (_, planned) = world.ask();
        assert!(matches!(
            planned,
            Planned::Asked {
                unkept: Some(Unkeyed::Overrides),
                ..
            }
        ));
        assert!(!world.entry().exists());
        // without CARGO_HOME or HOME, Cargo finds its home in the user database.
        let mut homeless = world.caller.clone();
        homeless
            .environment
            .retain(|(name, _)| name != "CARGO_HOME" && name != "HOME");
        assert_eq!(
            discover::discover(&homeless, Path::new("Cargo.toml")),
            Err(Unkeyed::NoHome)
        );
    }

    // a package Cargo planned from that the read set doesn't name leaves the plan unkept.
    #[test]
    fn a_package_the_read_set_misses_leaves_the_plan_unkept() {
        let world = World::new();
        let (asked, _) = world.ask();
        let reads = discover::discover(&world.caller, Path::new("Cargo.toml")).unwrap();
        assert_eq!(discover::covered(&reads, &asked.metadata), Ok(()));
        let without_core: Vec<key::Input> = reads
            .into_iter()
            .filter(|read| {
                let core = |path: &str| path.ends_with("core/Cargo.toml");
                !matches!(read, key::Input::Content { path, .. } if core(path))
            })
            .collect();
        assert!(matches!(
            discover::covered(&without_core, &asked.metadata),
            Err(Unkeyed::Uncovered(path)) if path.ends_with("core/Cargo.toml")
        ));
    }

    // the caller's override of rustc's printed version doesn't reach the version a plan hashes
    // into crate ids and `-C metadata`, which is what rustc hashes whatever the variable says.
    #[test]
    fn rustc_s_version_override_in_the_caller_s_environment_is_ignored() {
        let world = World::new();
        let mut overridden = Caller::current().unwrap();
        overridden.environment.push((
            crate::VERSION_OVERRIDE.into(),
            "9.9.9 (planted 2000-01-01)".into(),
        ));
        let dir = StoreDir::default();
        let probe = |caller: &Caller| {
            let probed = runtime()
                .block_on(Host::probe(
                    &dir,
                    &world.toolchain,
                    caller,
                    &crate::rustflags::Configs::default(),
                ))
                .unwrap();
            Host::read(probed).unwrap()
        };
        let (plain, planted) = (probe(&world.caller), probe(&overridden));
        assert_eq!(
            planted.crate_id_version().unwrap(),
            plain.crate_id_version().unwrap()
        );
        assert_eq!(planted.version, plain.version);
    }
}
