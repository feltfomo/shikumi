//! where a bar's Shikumi build places Shikumi's own directories, for a diagnostic that moves one
//! of them to another filesystem. it holds the one definition of the directories a build can
//! place. a build that places nothing leaves the layout Shikumi makes, and its records carry no
//! placement. docs/bench/bar.md, under "Placed directories, a diagnostic", says how the bar and
//! the verdict use it.
//!
//! what's placed is moved by a link to a directory under the place given. the round's end removes
//! what the round put there.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shikumi_contract::Text;

shikumi_contract::closed_set! {
    /// a directory of Shikumi's a build can place.
    Placeable {
        RunDirectories = "run-directories":
            "the engine's directory, its runs' outputs and slot views' roots among them, with the \
             cache's front tier, which shares its filesystem so an output moves there by a rename",
        State = "state": "the per-user state database, with its write-ahead log beside it",
    }
}

/// where a run placed each directory it placed, by the directory it was given.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct Placement(BTreeMap<Placeable, Text>);

/// SQLite's files beside a database, which have to land where the database was placed.
const BESIDE_DATABASE: [&str; 2] = ["-wal", "-shm"];

impl Placement {
    /// a placement from what the command line gave: each directory at most once.
    pub fn new(given: Vec<(Placeable, PathBuf)>) -> Result<Self, String> {
        let mut placed = BTreeMap::new();
        for (what, at) in given {
            let at = Text::new(at.display().to_string()).map_err(|e| format!("--place: {e}"))?;
            if placed.insert(what, at).is_some() {
                return Err(format!("--place names {what} twice"));
            }
        }
        Ok(Self(placed))
    }

    /// none for the layout Shikumi makes, which a record leaves out.
    pub fn named(&self) -> Option<&Self> {
        (!self.0.is_empty()).then_some(self)
    }

    /// what's placed, as a phrase for a verdict.
    pub fn describe(&self) -> String {
        self.0
            .keys()
            .map(|what| what.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// refuses `placements`, one per build, where two builds place anything under one place:
    /// their rounds' directories there would be one directory.
    pub fn distinct<'a>(placements: impl IntoIterator<Item = &'a Self>) -> Result<(), String> {
        let mut seen = std::collections::BTreeSet::new();
        for placement in placements {
            // one build may place several directories under one place. each has its own name in
            // the round's directory there.
            let places: std::collections::BTreeSet<&str> =
                placement.0.values().map(Text::as_str).collect();
            for place in places {
                if !seen.insert(place) {
                    return Err(format!(
                        "two Shikumi builds place directories under {place}"
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn places(&self, what: Placeable) -> bool {
        self.0.contains_key(&what)
    }

    /// the paths Shikumi uses for `what` in a round whose state root, `XDG_STATE_HOME`, is
    /// `state`, each with the name its placed directory takes.
    fn paths(what: Placeable, state: &Path) -> Vec<(PathBuf, String)> {
        let dir = shikumi_state::StateDir::in_state_home(state);
        match what {
            Placeable::RunDirectories => vec![
                (dir.engine(), "engine".to_owned()),
                (dir.handed(), "handed".to_owned()),
            ],
            // SQLite follows the database's link and keeps its log and shared memory beside the
            // target, but the state database's committer syncs the log by its own name beside the
            // database's path, so each of the three names is a link into the place.
            Placeable::State => {
                let database = dir.database();
                let name = |suffix: &str| {
                    let mut path = database.clone().into_os_string();
                    path.push(suffix);
                    let named = Path::new(&path)
                        .file_name()
                        .expect("the database has a file name")
                        .to_string_lossy()
                        .into_owned();
                    (PathBuf::from(path), named)
                };
                std::iter::once("")
                    .chain(BESIDE_DATABASE)
                    .map(name)
                    .collect()
            }
        }
    }

    /// where round `round`'s placed directories go under the place given for `what`.
    fn round_dir(&self, what: Placeable, round: u32) -> Option<PathBuf> {
        self.0
            .get(&what)
            .map(|at| Path::new(at.as_str()).join(format!("round-{round}")))
    }

    /// links each placed path in round `round` to a fresh directory under its place, before the
    /// round's first build. the state database's names are links to files its place holds once
    /// SQLite makes them.
    pub fn place(&self, round: u32, state: &Path) -> std::io::Result<()> {
        for &what in self.0.keys() {
            let placed = self
                .round_dir(what, round)
                .expect("a placed directory has a place");
            std::fs::create_dir_all(&placed)?;
            for (path, name) in Self::paths(what, state) {
                let target = placed.join(name);
                if what != Placeable::State {
                    std::fs::create_dir(&target)?;
                }
                std::fs::create_dir_all(path.parent().expect("Shikumi's paths have parents"))?;
                std::os::unix::fs::symlink(&target, &path)?;
            }
        }
        Ok(())
    }

    /// whether round `round`'s placed paths still lead where they were placed once its builds are
    /// done. each has to still be the link to its place, never a file or directory Shikumi or
    /// SQLite made in its stead. the state database has to have been made in its place.
    pub fn check(&self, round: u32, state: &Path) -> Result<(), String> {
        for &what in self.0.keys() {
            let placed = self
                .round_dir(what, round)
                .expect("a placed directory has a place");
            for (path, name) in Self::paths(what, state) {
                let target = placed.join(name);
                if std::fs::read_link(&path).ok().as_deref() != Some(target.as_path()) {
                    return Err(format!(
                        "{} doesn't lead to its place, {}",
                        path.display(),
                        target.display()
                    ));
                }
            }
            if what == Placeable::State && !placed.join("state.sqlite").is_file() {
                return Err(format!(
                    "the placed state database wasn't made in {}",
                    placed.display()
                ));
            }
        }
        Ok(())
    }

    /// removes round `round`'s placed directories.
    pub fn clean(&self, round: u32) -> std::io::Result<()> {
        for &what in self.0.keys() {
            let placed = self
                .round_dir(what, round)
                .expect("a placed directory has a place");
            match shikumi_tree::remove_tree(&placed) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }
}

/// how a bar names the Shikumi build of `built` placed as `placement` says, in its rows and its
/// kept traces' file names: by what it built, then what it placed, so two builds of one checkout
/// placed differently are two candidates.
pub fn candidate(built: &crate::identity::Built, placement: Option<&Placement>) -> String {
    let name = built.name();
    match placement {
        Some(placement) => {
            let placed: Vec<&str> = placement.0.keys().map(|what| what.as_str()).collect();
            format!("{name}-placed-{}", placed.join("-"))
        }
        None => name,
    }
}

/// how a bar names the build `record` timed, as its step marks and rows do: Cargo's by its
/// candidate's name, `cargo`, and a Shikumi build as [`candidate`] names it.
pub fn of_record(record: &crate::record::Record) -> String {
    match (record.candidate().mechanism, record.built()) {
        (crate::record::Mechanism::Cargo, _) | (_, None) => {
            record.candidate().name.as_str().to_owned()
        }
        (_, Some(built)) => candidate(built, record.placement()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // every directory a run can place is placed by a link to a directory of the round's own, made
    // before the round. its round's end takes what's under the place away. the state database is
    // a link to a file in its place, where SQLite writes its log and shared memory. a database
    // opened through the link has both in the place while it's open, and none beside the link.
    #[test]
    fn every_placeable_directory_lands_in_its_place_with_the_database_s_log() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state");
        let placement = Placement::new(
            Placeable::ALL
                .iter()
                .map(|&what| (what, directory.path().join(format!("place-{what}"))))
                .collect(),
        )
        .unwrap();
        placement.place(0, &state).unwrap();
        for &what in Placeable::ALL {
            for (path, name) in Placement::paths(what, &state) {
                let link = std::fs::read_link(&path).unwrap();
                assert_eq!(
                    link,
                    directory
                        .path()
                        .join(format!("place-{what}"))
                        .join("round-0")
                        .join(name),
                    "{what} isn't linked to its place"
                );
            }
        }
        let database = shikumi_state::Database::open(
            &shikumi_state::StateDir::in_state_home(&state).database(),
        )
        .unwrap();
        // a provenance record waits for the disk, which the committer gives it by syncing the log
        // by its name beside the database's path, as a build's records do.
        let record = shikumi_state::OutputRecord {
            path: shikumi_derivation::StorePath::from_base_name(
                "0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-placed",
            )
            .unwrap(),
            facts: shikumi_state::Facts {
                provenance: shikumi_state::Provenance::Asserted,
                nar_hash: shikumi_derivation::Sha256::from_bytes([1; 32]),
                redistribution: shikumi_state::Redistribution::Allowed,
                family: None,
                home: shikumi_state::Home::Store,
            },
        };
        database
            .write(move |write| write.record_outputs(&[record]))
            .expect("a durable write through the placed database commits");
        let placed = directory.path().join("place-state/round-0");
        for suffix in BESIDE_DATABASE {
            assert!(
                placed.join(format!("state.sqlite{suffix}")).exists(),
                "SQLite's {suffix} isn't in the place while the database is open"
            );
        }
        placement.check(0, &state).unwrap();
        drop(database);
        placement.clean(0).unwrap();
        for &what in Placeable::ALL {
            assert!(
                !directory
                    .path()
                    .join(format!("place-{what}/round-0"))
                    .exists()
            );
        }
    }

    // a directory placed twice is refused, and a run that places nothing names no placement.
    #[test]
    fn a_directory_is_placed_once_and_no_placement_is_named_as_none() {
        let twice = vec![
            (Placeable::State, PathBuf::from("/a")),
            (Placeable::State, PathBuf::from("/b")),
        ];
        assert!(Placement::new(twice).unwrap_err().contains("twice"));
        assert_eq!(Placement::new(Vec::new()).unwrap().named(), None);
    }

    // the bar's page names the placeable directories in one sentence: every one of them, and no
    // other name.
    #[test]
    fn the_bar_page_names_every_placeable_directory() {
        let page = include_str!("../../docs/bench/bar.md");
        let sentence = page
            .split("\n\n")
            .find(|paragraph| paragraph.starts_with("The directories are "))
            .expect("the bar's page names the directories a build can place");
        let named: Vec<&str> = sentence.split('`').skip(1).step_by(2).collect();
        let placeable: Vec<&str> = Placeable::ALL.iter().map(|place| place.as_str()).collect();
        assert_eq!(named, placeable, "{sentence}");
    }
}
