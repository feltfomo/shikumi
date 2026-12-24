//! this generation beside a binary from before generations. what such a binary left is planted
//! where it kept it, and a build of this one and its owner's upkeep leave all of it as it was.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Template, Work as Working, Writes};
use shikumi_derivation::{Sha256, StoreName, StorePath};
use shikumi_engine::{Choice, Config, Engine, Plan, Rooting, Unit, Warm, WorkPlace};
use shikumi_outputs::Generations;
use shikumi_state::locks::Locks;
use shikumi_state::memory::{Machine, Root, Work, place};
use shikumi_state::{Database, StateDir, generation};
use shikumi_testing::runtime;
use shikumi_trace::{Chain, Trace};

mod common;
#[path = "common/config.rs"]
mod config;

/// what a build by a5ef237f left, its owner's upkeep held off so its outputs were still in the
/// front tier. a line is a place, a kind and a mode, a path there and, after a tab, what a file
/// holds or a link names. `{state}` is the state directory.
const LEFT: &str = include_str!("fixtures/before-generations.txt");

/// the memory filesystem's size, past the reserve a build in memory has to find free. it costs
/// nothing, since a size only caps what's written.
const MEMORY: u64 = 4 << 30;

/// the places a user's Shikumi keeps things, by the names [`LEFT`] gives them.
struct Places {
    cache: PathBuf,
    state: PathBuf,
    memory: Option<PathBuf>,
    worktree: PathBuf,
}

impl Places {
    fn at(&self, place: &str) -> Option<&Path> {
        match place {
            "cache" => Some(&self.cache),
            "state" => Some(&self.state),
            "memory" => self.memory.as_deref(),
            "worktree" => Some(&self.worktree),
            _ => panic!("the fixture names no place of Shikumi's: {place}"),
        }
    }

    /// makes everything [`LEFT`] lists in the places there are.
    fn plant(&self) {
        // the user's own directory on a filesystem everyone writes to is private, or it isn't used.
        if let Some(memory) = &self.memory {
            std::fs::create_dir(memory).unwrap();
            let private = std::os::unix::fs::PermissionsExt::from_mode(0o700);
            std::fs::set_permissions(memory, private).unwrap();
        }
        for line in LEFT.lines().filter(|line| !line.starts_with('#')) {
            let (line, holds) = line.split_once('\t').unwrap_or((line, "left\n"));
            let [place, kind, mode, path] = line.splitn(4, ' ').collect::<Vec<_>>()[..] else {
                panic!("not a line of the fixture: {line}");
            };
            let Some(place) = self.at(place) else {
                continue;
            };
            let at = place.join(path);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            match kind {
                "d" => std::fs::create_dir_all(&at).unwrap(),
                "f" => {
                    let holds = holds.replace("{state}", self.state.to_str().unwrap());
                    std::fs::write(&at, holds.replace("\\n", "\n")).unwrap();
                }
                "l" => {
                    std::os::unix::fs::symlink(holds, &at).unwrap();
                    continue;
                }
                _ => panic!("not a kind the fixture has: {line}"),
            }
            let mode = u32::from_str_radix(mode, 8).unwrap();
            std::fs::set_permissions(&at, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .unwrap();
        }
    }

    /// everything in the places, by its path. a file is its mode, its times and its bytes, and a
    /// directory its mode alone, since one that gains an entry of this generation's has new times.
    fn seen(&self) -> BTreeMap<PathBuf, (u32, i64, i64, Vec<u8>)> {
        let mut seen = BTreeMap::new();
        let mut left: Vec<PathBuf> = [Some(&self.cache), Some(&self.state), self.memory.as_ref()]
            .into_iter()
            .flatten()
            .chain([&self.worktree])
            .cloned()
            .collect();
        while let Some(at) = left.pop() {
            let meta = std::fs::symlink_metadata(&at).unwrap();
            if meta.is_dir() {
                left.extend(std::fs::read_dir(&at).unwrap().map(|e| e.unwrap().path()));
                seen.insert(at, (meta.mode(), 0, 0, Vec::new()));
            } else if meta.is_file() {
                let bytes = std::fs::read(&at).unwrap();
                let times = (meta.ctime(), meta.ctime_nsec());
                seen.insert(at, (meta.mode(), times.0, times.1, bytes));
            } else {
                let named = std::fs::read_link(&at).map_or(Vec::new(), |to| {
                    std::os::unix::ffi::OsStringExt::into_vec(to.into_os_string())
                });
                seen.insert(at, (meta.mode(), 0, 0, named));
            }
        }
        seen
    }
}

/// a plan of one unit, which writes a file and leaves a session.
struct One {
    units: Vec<Unit>,
    store: common::Store,
}

impl One {
    fn new(store: &common::Store) -> Self {
        Self {
            units: vec![Unit {
                name: "one".to_owned(),
                inputs: Vec::new(),
            }],
            store: store.clone(),
        }
    }
}

impl Plan for One {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, _unit: usize, _inputs: &[StorePath]) -> Result<Action, String> {
        let written = self.store.in_directory("echo one > $out");
        let script = format!("echo kept > /build/incremental/reads; {written}");
        Ok(Action::new(
            StoreName::new("one").map_err(|e| e.to_string())?,
            Family::new("test").map_err(|e| e.to_string())?,
            Working::Compile,
            Writes::Directory,
            "x86_64-linux",
            Program {
                package: self.store.busybox.clone(),
                path: "bin/busybox".to_owned(),
            },
            self.store.busybox.clone(),
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(script)))
    }

    fn warm(
        &self,
        _unit: usize,
        _inputs: &[StorePath],
        _action: &Action,
        env: &BTreeMap<String, String>,
        _on_disk: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<Warm> {
        Some(Warm {
            key: Sha256::from_bytes([1; 32]),
            bound_at: PathBuf::from("/build/incremental"),
            reads: PathBuf::from("reads"),
            work: None,
            env: env.clone(),
        })
    }
}

/// builds a unit that keeps a session, roots it in the worktree and runs its owner's upkeep, all
/// in `home` and, where it's given, the memory filesystem at `memory`. nothing an older binary
/// left changes, and what's new beside it is this generation's or the locks every one shares.
fn leaves_the_older_one_alone(memory: Option<&Path>) {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let user = rustix::process::getuid().as_raw();
    let places = Places {
        cache: home.join("cache/shikumi"),
        state: home.join("state/shikumi"),
        memory: memory.map(|mount| mount.join(format!("shikumi-{user}"))),
        worktree: home.join("worktree/.shikumi"),
    };
    places.plant();
    let before = places.seen();

    let meminfo = home.join("meminfo");
    std::fs::write(
        &meminfo,
        "MemTotal:       33554432 kB\nMemAvailable:   16777216 kB\n",
    )
    .unwrap();
    let root = memory.map(|mount| {
        Root::find_at(mount, Machine::at(&meminfo)).expect("the namespace mounts a filesystem")
    });
    let state = StateDir::in_state_home(&home.join("state"));
    let cache = shikumi_cache::CacheDir::in_home(&home.join("cache"));
    let locks = Locks::of(&state, root.as_ref(), &places.cache);
    let database = Database::open(&state.database()).unwrap();
    let generations =
        Generations::for_worktree(&home.join("worktree"), NonZeroUsize::new(2).unwrap());
    let roots = generations.dir().to_owned();
    database
        .write(move |write| shikumi_cache::register_worktree(write, &roots))
        .unwrap();
    let placed = place((root.as_ref(), locks.building().unwrap()), &state, |_| {}).unwrap();
    assert_eq!(
        matches!(placed.work, Work::InMemory { .. }),
        memory.is_some(),
        "{:?}",
        placed.work
    );
    let at = |which: fn(&shikumi_state::memory::Dirs) -> &PathBuf| WorkPlace {
        dir: which(placed.work.dirs()).clone(),
        disk: placed.work.disk().map(|disk| which(disk).clone()),
    };
    let handed = at(|dirs| &dirs.handed);
    let fetching = shikumi_engine::Fetching::of(&state, root.as_ref(), &placed.work);
    let downloads = shikumi_engine::Fetching::every(&state, root.as_ref());
    let store = common::Store::new();
    runtime().block_on(async {
        let (engine, fallback) = Engine::new(
            store.shared(),
            database.clone(),
            Config {
                work_dir: at(|dirs| &dirs.engine),
                cache: shikumi_engine::Cache {
                    dir: cache.clone(),
                    handed: handed.clone(),
                    locks: locks.clone(),
                    fetching: fetching.clone(),
                },
                sessions: Some(shikumi_engine::Sessions::of(&cache, generations.dir())),
                machine: Some(Machine::at(&meminfo)),
                ..config::config(
                    store.dir().clone(),
                    home,
                    NonZeroUsize::new(2).unwrap(),
                    Choice::Edit,
                )
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        let built = engine
            .build_rooted(
                Arc::new(One::new(&store)),
                &Arc::new(Trace::start()),
                Chain::start(),
                &Rooting {
                    generations: generations.clone(),
                    cached: false,
                    interrupt: None,
                    owner: false,
                    registered: shikumi_engine::Registered::done(),
                },
            )
            .await
            .unwrap();
        assert_eq!(built.handed.len(), 1);
    });
    drop(placed);
    let handed: Vec<PathBuf> = std::iter::once(handed.dir).chain(handed.disk).collect();
    let kept = shikumi_engine::upkeep(
        root,
        &locks,
        shikumi_cache::Caching {
            cache: &shikumi_cache::Cache::new(cache, database.clone()),
            handed: &handed,
            downloads: &downloads,
            evicting: &[],
        },
        &Trace::start(),
    );
    assert_eq!(kept.warnings, Vec::<String>::new());
    let rows = shikumi_cache::testing::rows(&database);
    assert!(
        rows.len() == 1 && rows[0].front.is_none(),
        "the owner landed nothing"
    );

    let after = places.seen();
    let changed: Vec<&PathBuf> = before
        .iter()
        .filter(|(path, was)| after.get(*path) != Some(was))
        .map(|(path, _)| path)
        .collect();
    assert_eq!(changed, Vec::<&PathBuf>::new(), "of the older binary's");
    // what's new right in a place an older binary's sweeps look through. in the memory root those
    // take a directory that a record beside it, `.for`, or its own name, `.going-`, gives them.
    let new: BTreeSet<&str> = after
        .keys()
        .filter(|path| !before.contains_key(*path))
        .filter(|path| before.contains_key(path.parent().unwrap()))
        .map(|path| path.file_name().unwrap().to_str().unwrap())
        .collect();
    let own = generation::within(Path::new(""));
    assert_eq!(new, BTreeSet::from([own.to_str().unwrap(), "locks"]));
}

#[test]
fn an_older_binary_s_state_is_untouched_with_no_memory_root() {
    leaves_the_older_one_alone(None);
}

#[test]
fn an_older_binary_s_state_is_untouched_with_a_memory_root() {
    shikumi_testing::passes_with_memory(
        "an_older_binary_s_state_is_untouched_with_a_memory_root_inside",
        MEMORY,
    );
}

#[test]
#[ignore = "run in a namespace of its own by an_older_binary_s_state_is_untouched_with_a_memory_root"]
fn an_older_binary_s_state_is_untouched_with_a_memory_root_inside() {
    shikumi_testing::in_memory_of_its_own();
    leaves_the_older_one_alone(Some(Path::new(shikumi_testing::MEMORY)));
}
