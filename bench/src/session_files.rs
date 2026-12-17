//! what a worktree's kept sessions hold, file by file, and what each of its builds changed of
//! them. a bar takes a manifest of a worktree's sessions after a build and its owner, outside
//! every timer, one line per build. `bar session-changes` reads a build's manifest against the one
//! before it. it answers how much of a new session's bytes an earlier session already held, by
//! inode and by content. that's what a store of sessions by file would save over one by whole
//! session.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use shikumi_contract::{Sha256, Text, contract_version};
use shikumi_parallel::rayon::prelude::*;

use crate::record::Scenario;

contract_version!(ManifestVersion, 1, 0);

/// in a slot, the directory its session is in, as the engine keeps it.
const SESSION: &str = "session";

/// a component of a session file's path that names one of rustc's sessions, as a file's name is
/// written, so it's the same name in every session of a crate.
const ANY_SESSION: &str = "s-*";

/// a worktree's sessions as one of a bar's Shikumi builds left them, once its owner was done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    title = "Shikumi bench session manifest",
    transform = shikumi_contract::require_all_properties
)]
pub struct Manifest {
    schema_version: ManifestVersion,
    pub round: u32,
    /// the row whose timed build left the sessions.
    pub scenario: Scenario,
    /// the build, as the bar's rows name it.
    pub candidate: Text,
    /// every regular file in every slot's session, in path order.
    pub files: Vec<File>,
}

/// one file of a slot's session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct File {
    /// the slot's name, its key.
    pub slot: Text,
    /// the rustc session the file is in, by its directory's name. null for a file of the slot's
    /// session outside every one, such as what the builder records beside them.
    #[serde(deserialize_with = "Option::deserialize")]
    pub session: Option<Text>,
    /// the file's path in the slot's session, its rustc session component written as `s-*`.
    pub name: Text,
    pub inode: u64,
    pub bytes: u64,
    pub sha256: Sha256,
}

impl Manifest {
    pub fn to_json_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("a manifest always serializes");
        line.push('\n');
        line
    }
}

/// the schema of one line of a bar's `--session-manifests`.
pub fn manifest_schema() -> Schema {
    schemars::schema_for!(Manifest)
}

/// the build of a campaign that left a worktree's sessions as a manifest finds them.
#[derive(Debug, Clone)]
pub struct LeftBy {
    pub round: u32,
    pub scenario: Scenario,
    pub candidate: String,
}

/// the manifest of the worktree's sessions at `sessions`, through its link where it's one, as the
/// build `left_by` left them. it reads every file once, on the pool's threads, and changes nothing
/// a kept session's stats record: a read moves no size, time or inode the stat cache holds. it
/// blocks.
pub fn take(
    sessions: &Path,
    LeftBy {
        round,
        scenario,
        candidate,
    }: LeftBy,
) -> Result<Manifest, String> {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    let slots = std::fs::read_dir(sessions).map_err(reading(sessions))?;
    for slot in slots {
        let slot = slot.map_err(reading(sessions))?;
        let session = slot.path().join(SESSION);
        // the directory's other entries, its locks, clock and set-aside, hold no session.
        if !session.is_dir() {
            continue;
        }
        let name = slot.file_name().to_string_lossy().into_owned();
        let mut pending = vec![session];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).map_err(reading(&dir))? {
                let entry = entry.map_err(reading(&dir))?;
                let kind = entry.file_type().map_err(reading(&entry.path()))?;
                if kind.is_dir() {
                    pending.push(entry.path());
                } else if kind.is_file() {
                    found.push((name.clone(), entry.path()));
                }
            }
        }
    }
    let mut files: Vec<File> = found
        .par_iter()
        .map(|(slot, path)| {
            let meta = std::fs::metadata(path).map_err(reading(path))?;
            let bytes = std::fs::read(path).map_err(reading(path))?;
            let inside = path
                .strip_prefix(sessions.join(slot).join(SESSION))
                .expect("a session's file is under its slot's session");
            let (session, name) = named(inside);
            let text = |value: String| Text::new(value).map_err(|e| e.to_string());
            Ok(File {
                slot: text(slot.clone())?,
                session: session.map(text).transpose()?,
                name: text(name)?,
                inode: meta.ino(),
                bytes: meta.size(),
                sha256: Sha256::of(&bytes),
            })
        })
        .collect::<Result<_, String>>()?;
    files.sort_by(|a, b| (&a.slot, &a.name, &a.session).cmp(&(&b.slot, &b.name, &b.session)));
    Ok(Manifest {
        schema_version: ManifestVersion,
        round,
        scenario,
        candidate: Text::new(candidate).map_err(|e| e.to_string())?,
        files,
    })
}

fn reading(path: &Path) -> impl FnOnce(std::io::Error) -> String + '_ {
    move |e| format!("reading {}: {e}", path.display())
}

/// the rustc session a path inside a slot's session is in, and its name with that component
/// written as [`ANY_SESSION`]. a worktree's sessions directory holds a slot per key, each with the
/// session rustc keeps there in `session`, inside which rustc names its own sessions as
/// [`shikumi_rustc_session::SessionName`] reads them.
fn named(inside: &Path) -> (Option<String>, String) {
    let mut session = None;
    let parts: Vec<String> = inside
        .components()
        .map(|part| {
            let part = part.as_os_str().to_string_lossy().into_owned();
            if session.is_none() && shikumi_rustc_session::SessionName::of(&part).is_session() {
                session = Some(part);
                ANY_SESSION.to_owned()
            } else {
                part
            }
        })
        .collect();
    (session, parts.join("/"))
}

shikumi_contract::closed_set! {
    /// what a session file is, by its name: the files rustc 1.99.0 and 1.100.0 write for a session
    /// (rustc_incremental/src/persist/fs.rs).
    Kind {
        DepGraph = "dep-graph",
        QueryCache = "query-cache",
        WorkProducts = "work-products",
        Object = "object",
        Other = "other",
    }
}

impl Kind {
    fn of(name: &str) -> Self {
        match name.rsplit('/').next().unwrap_or(name) {
            "dep-graph.bin" => Self::DepGraph,
            "query-cache.bin" => Self::QueryCache,
            "work-products.bin" => Self::WorkProducts,
            file if file.ends_with(".o") => Self::Object,
            _ => Self::Other,
        }
    }
}

shikumi_contract::closed_set! {
    /// how a new session's file stands against the earlier manifest's files of its slot.
    Class {
        /// the same inode as one of them: rustc linked it from the earlier session.
        SharedInode = "shared-inode",
        /// another inode with the same bytes as a file of the same name there.
        SameBytes = "same-bytes",
        /// a file of the same name there, with other bytes.
        Changed = "changed",
        /// no file of that name there.
        New = "new",
    }
}

/// what one build changed of its worktree's sessions, against the build before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    pub round: u32,
    pub candidate: String,
    pub from: Scenario,
    pub to: Scenario,
    /// the rustc sessions the later manifest has and the earlier doesn't.
    pub sessions: usize,
    /// the slots those sessions are in.
    pub slots: usize,
    /// the new sessions' files' bytes and count, by kind and class.
    pub cells: BTreeMap<(Kind, Class), (u64, u64)>,
}

impl Changes {
    pub fn bytes(&self) -> u64 {
        self.cells.values().map(|(bytes, _)| bytes).sum()
    }

    /// the new sessions' bytes in `class`, of every kind.
    pub fn class_bytes(&self, class: Class) -> u64 {
        self.cells
            .iter()
            .filter(|((_, of), _)| *of == class)
            .map(|(_, (bytes, _))| bytes)
            .sum()
    }
}

/// each manifest of `manifests` against the one before it of the same round and build, in the
/// order they were taken.
pub fn changes(manifests: &[Manifest]) -> Vec<Changes> {
    let mut last: HashMap<(u32, &str), &Manifest> = HashMap::new();
    let mut all = Vec::new();
    for manifest in manifests {
        let key = (manifest.round, manifest.candidate.as_str());
        if let Some(earlier) = last.insert(key, manifest) {
            all.push(between(earlier, manifest));
        }
    }
    all
}

/// what `later` changed against `earlier`: each file of a rustc session `later` has and
/// `earlier` doesn't, classed against `earlier`'s files of the same slot.
fn between(earlier: &Manifest, later: &Manifest) -> Changes {
    let mut inodes: HashMap<&str, BTreeSet<u64>> = HashMap::new();
    let mut named: HashMap<(&str, &str), Vec<Sha256>> = HashMap::new();
    let mut sessions: BTreeSet<(&str, &str)> = BTreeSet::new();
    for file in &earlier.files {
        inodes
            .entry(file.slot.as_str())
            .or_default()
            .insert(file.inode);
        named
            .entry((file.slot.as_str(), file.name.as_str()))
            .or_default()
            .push(file.sha256);
        if let Some(session) = &file.session {
            sessions.insert((file.slot.as_str(), session.as_str()));
        }
    }
    let mut cells: BTreeMap<(Kind, Class), (u64, u64)> = BTreeMap::new();
    let mut new: BTreeSet<(&str, &str)> = BTreeSet::new();
    for file in &later.files {
        let Some(session) = &file.session else {
            continue;
        };
        let at = (file.slot.as_str(), session.as_str());
        if sessions.contains(&at) {
            continue;
        }
        new.insert(at);
        let shared = inodes
            .get(file.slot.as_str())
            .is_some_and(|inodes| inodes.contains(&file.inode));
        let class = match named.get(&(file.slot.as_str(), file.name.as_str())) {
            _ if shared => Class::SharedInode,
            Some(hashes) if hashes.contains(&file.sha256) => Class::SameBytes,
            Some(_) => Class::Changed,
            None => Class::New,
        };
        let cell = cells
            .entry((Kind::of(file.name.as_str()), class))
            .or_default();
        cell.0 += file.bytes;
        cell.1 += 1;
    }
    Changes {
        round: later.round,
        candidate: later.candidate.as_str().to_owned(),
        from: earlier.scenario,
        to: later.scenario,
        sessions: new.len(),
        slots: new
            .iter()
            .map(|(slot, _)| slot)
            .collect::<BTreeSet<_>>()
            .len(),
        cells,
    }
}

/// reads a `--session-manifests` file's lines, in order.
pub fn read(text: &str) -> Result<Vec<Manifest>, String> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(at, line)| serde_json::from_str(line).map_err(|e| format!("line {}: {e}", at + 1)))
        .collect()
}

/// each build's changes as a table of bytes and files by kind and class, each class's share of
/// the new sessions' bytes after it.
pub fn render(all: &[Changes]) -> String {
    use crate::table::{Align, Table};
    let mut out = String::new();
    if all.is_empty() {
        out.push_str("no build has a manifest before it of the same round and build\n");
        return out;
    }
    let mib = |bytes: u64| format!("{:.1}", crate::mib(bytes));
    let share = |part: u64, whole: u64| match whole {
        0 => "-".to_owned(),
        _ => format!("{:.1}%", part as f64 * 100.0 / whole as f64),
    };
    for changes in all {
        let whole = changes.bytes();
        writeln!(
            out,
            "\nround {} {}: {} to {}: {} new sessions in {} slots, {} MiB",
            changes.round,
            changes.candidate,
            changes.from.name(),
            changes.to.name(),
            changes.sessions,
            changes.slots,
            mib(whole)
        )
        .expect("writing to a String can't fail");
        let mut table = Table::new(&[
            ("kind", Align::Left),
            ("class", Align::Left),
            ("MiB", Align::Right),
            ("files", Align::Right),
            ("share", Align::Right),
        ]);
        for ((kind, class), (bytes, files)) in &changes.cells {
            table.row(vec![
                kind.to_string(),
                class.to_string(),
                mib(*bytes),
                files.to_string(),
                share(*bytes, whole),
            ]);
        }
        for &class in Class::ALL {
            let bytes = changes.class_bytes(class);
            table.row(vec![
                "all".to_owned(),
                class.to_string(),
                mib(bytes),
                String::new(),
                share(bytes, whole),
            ]);
        }
        out.push_str(&table.render());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a cold session of one crate in `slot`, as rustc leaves one: a dep graph, a query cache and
    /// two objects, with its lock file beside it.
    fn cold(slot: &Path) -> PathBuf {
        let session = slot.join(SESSION).join("krate-1a2b/s-ho1-abc-1");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("dep-graph.bin"), vec![1; 400]).unwrap();
        std::fs::write(session.join("query-cache.bin"), vec![2; 300]).unwrap();
        std::fs::write(session.join("a.o"), vec![3; 200]).unwrap();
        std::fs::write(session.join("b.o"), vec![4; 100]).unwrap();
        std::fs::write(slot.join(SESSION).join("krate-1a2b/s-ho1-abc-1.lock"), b"").unwrap();
        std::fs::write(slot.join(SESSION).join("reads"), b"r").unwrap();
        session
    }

    // an edited session is classed file by file against the cold one before it:
    // - a work product rustc linked over shares its inode.
    // - a file rewritten with the same bytes is the same bytes.
    // - one rewritten with others is changed.
    // - one the cold session lacked is new.
    // its share of each comes back by kind. the cold session's own files and a slot nothing
    // rebuilt count for nothing. a manifest reads back as it was written.
    #[test]
    fn an_edited_session_s_files_come_back_by_inode_bytes_and_name() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let slot = sessions.join("aaaa");
        let first = cold(&slot);
        cold(&sessions.join("bbbb"));
        std::fs::write(sessions.join("aaaa.lock"), b"").unwrap();
        let left_by = |scenario| LeftBy {
            round: 0,
            scenario,
            candidate: "built".to_owned(),
        };
        let earlier = take(&sessions, left_by(Scenario::Cold)).unwrap();
        let edited = slot.join(SESSION).join("krate-1a2b/s-ho2-def-1");
        std::fs::create_dir_all(&edited).unwrap();
        std::fs::hard_link(first.join("a.o"), edited.join("a.o")).unwrap();
        std::fs::write(edited.join("query-cache.bin"), vec![2; 300]).unwrap();
        std::fs::write(edited.join("dep-graph.bin"), vec![9; 500]).unwrap();
        std::fs::write(edited.join("c.o"), vec![5; 50]).unwrap();
        let later = take(&sessions, left_by(Scenario::OneFunctionEdit)).unwrap();
        let text = format!("{}{}", earlier.to_json_line(), later.to_json_line());
        let read = read(&text).unwrap();
        assert_eq!(read, [earlier, later]);
        let all = changes(&read);
        assert_eq!(all.len(), 1);
        let changed = &all[0];
        assert_eq!((changed.sessions, changed.slots), (1, 1));
        assert_eq!(
            changed.cells,
            BTreeMap::from([
                ((Kind::DepGraph, Class::Changed), (500, 1)),
                ((Kind::QueryCache, Class::SameBytes), (300, 1)),
                ((Kind::Object, Class::SharedInode), (200, 1)),
                ((Kind::Object, Class::New), (50, 1)),
            ])
        );
        assert_eq!(changed.bytes(), 1050);
        assert_eq!(changed.class_bytes(Class::SharedInode), 200);
        let rendered = render(&all);
        assert!(
            rendered.contains("cold to one-function-edit: 1 new sessions in 1 slots"),
            "{rendered}"
        );
    }

    // a session file's name takes its rustc session out and keeps everything else, the lock file
    // beside a session included, and a file outside every session has none.
    #[test]
    fn a_name_drops_only_its_rustc_session() {
        assert_eq!(
            named(Path::new("krate-1a2b/s-ho1-abc-1/dep-graph.bin")),
            (
                Some("s-ho1-abc-1".to_owned()),
                "krate-1a2b/s-*/dep-graph.bin".to_owned()
            )
        );
        assert_eq!(
            named(Path::new("krate-1a2b/s-ho1-abc-1.lock")),
            (None, "krate-1a2b/s-ho1-abc-1.lock".to_owned())
        );
        assert_eq!(named(Path::new("reads")), (None, "reads".to_owned()));
    }

    // manifests pair within one round and build, each with the one taken before it, so another
    // build's manifest between them doesn't break the pair, and a round's first has none.
    #[test]
    fn a_manifest_pairs_with_the_last_of_its_round_and_build() {
        let manifest = |round: u32, scenario: Scenario, candidate: &str| Manifest {
            schema_version: ManifestVersion,
            round,
            scenario,
            candidate: Text::new(candidate.to_owned()).unwrap(),
            files: Vec::new(),
        };
        let all = changes(&[
            manifest(0, Scenario::Cold, "a"),
            manifest(0, Scenario::Cold, "b"),
            manifest(0, Scenario::OneFunctionEdit, "a"),
            manifest(1, Scenario::Cold, "a"),
            manifest(0, Scenario::OneFunctionEdit, "b"),
        ]);
        let pairs: Vec<(u32, &str, Scenario)> = all
            .iter()
            .map(|one| (one.round, one.candidate.as_str(), one.to))
            .collect();
        assert_eq!(
            pairs,
            [
                (0, "a", Scenario::OneFunctionEdit),
                (0, "b", Scenario::OneFunctionEdit)
            ]
        );
    }

    // the readings page's table of classes is the reader's copy of `Class`: it names every class
    // and nothing else.
    #[test]
    fn the_readings_page_lists_every_class() {
        let page = include_str!("../../docs/bench/readings.md");
        let listed: Vec<&str> = page
            .lines()
            .skip_while(|line| !line.starts_with("| Class |"))
            .skip(2)
            .take_while(|line| line.starts_with('|'))
            .filter_map(|row| {
                row.strip_prefix("| `")?
                    .split_once('`')
                    .map(|(name, _)| name)
            })
            .collect();
        let classes: Vec<&str> = Class::ALL.iter().map(|class| class.as_str()).collect();
        assert_eq!(listed, classes);
    }
}
