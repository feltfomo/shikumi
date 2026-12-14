//! a world for the owned sandbox's warm-state tests: a store, a state database and a cache in a
//! directory of the test's own, engines over them, and units that each keep warm state of their
//! own key. the warm integration tests and the engine's own tests both build in it, the latter to
//! read the engine's crate-internal probes.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_derivation::{Sha256, StoreName, StorePath};
use shikumi_engine::{Built, Choice, Config, Engine, Plan, Unit, Warm};
use shikumi_state::Database;
use shikumi_trace::Trace;
use shikumi_transport::{MemoryHold, MemoryStore, StoreTransport};
use tokio::io::AsyncReadExt;

use crate::common;

/// where the engine binds a run's warm directory in its sandbox.
pub(crate) const BOUND_AT: &str = "/build/incremental";
/// where a test's program finds its directory: `w`, set before anything moves `$out`.
pub(crate) const AT: &str = "$w";

/// `script` in its output's directory, with `w` naming the session its run was given.
pub(crate) fn in_session(store: &common::Store, script: &str) -> String {
    format!("w={BOUND_AT}; {}", store.in_directory(script))
}

pub(crate) struct World {
    pub(crate) directory: tempfile::TempDir,
    pub(crate) store: common::Store,
    pub(crate) database: Database,
}

impl World {
    pub(crate) fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        // the world's builds run in a boot of its own, as a binary gives its database the
        // machine's, so their kept sessions vouch by their stats from one build to the next.
        let boot = directory.path().join("boot");
        std::fs::write(&boot, "world\n").unwrap();
        let database = Database::open(&directory.path().join("state.sqlite"))
            .unwrap()
            .with_boot(shikumi_state::Boot::at(&boot));
        let store = common::Store::new();
        Self {
            directory,
            store,
            database,
        }
    }

    /// a worktree's sessions, by name, its roots directory made, as a worktree that's there has.
    pub(crate) fn sessions(&self, worktree: &str) -> shikumi_engine::Sessions {
        let roots = self.roots(worktree);
        std::fs::create_dir_all(&roots).unwrap();
        shikumi_engine::Sessions::of(&self.cache(), &roots)
    }

    /// a worktree's roots directory, by name.
    pub(crate) fn roots(&self, worktree: &str) -> PathBuf {
        self.directory.path().join(worktree).join("roots")
    }

    /// an engine with a work directory of its own, as each command's is in practice: run
    /// directories and jobservers are numbered within a process.
    pub(crate) async fn engine(
        &self,
        sessions: Option<shikumi_engine::Sessions>,
    ) -> Engine<MemoryStore> {
        self.engine_in(self.database.clone(), sessions, None).await
    }

    /// [`World::engine`] with `database`, such as the world's in a boot of its own, reading the
    /// machine's memory from `machine`, a file of the test's own written as `/proc/meminfo`,
    /// where there's one.
    pub(crate) async fn engine_in(
        &self,
        database: Database,
        sessions: Option<shikumi_engine::Sessions>,
        machine: Option<&Path>,
    ) -> Engine<MemoryStore> {
        let work = tempfile::tempdir_in(self.directory.path()).unwrap().keep();
        let (engine, fallback) = Engine::new(
            self.store.shared(),
            database,
            Config {
                work_dir: shikumi_engine::WorkPlace::on_disk(work),
                sessions,
                machine: machine.map(shikumi_state::memory::Machine::at),
                ..crate::config::config(
                    self.store.dir().clone(),
                    self.directory.path(),
                    NonZeroUsize::new(2).unwrap(),
                    Choice::Edit,
                )
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        engine
    }

    /// builds `plan`, returning its first output's contents and the whole build.
    pub(crate) async fn built(
        &self,
        engine: &Engine<MemoryStore>,
        plan: impl Plan,
    ) -> (String, Built<MemoryHold>) {
        let built = engine
            .build(
                Arc::new(plan),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&self.nar(&built.units[0].output).await).into_owned();
        (text, built)
    }

    /// the world's cache.
    pub(crate) fn cache(&self) -> shikumi_state::CacheDir {
        shikumi_state::CacheDir::new(self.directory.path().join("cache"))
    }

    /// `path`'s NAR where its home keeps it: the cache's copy, read under a lease so the owner
    /// can't release it meanwhile, or else the store.
    pub(crate) async fn nar(&self, path: &StorePath) -> Vec<u8> {
        let cache = self.cache();
        let reading = shikumi_engine::Leasing::new(cache.clone());
        let rows = reading
            .read(&self.database, std::slice::from_ref(path))
            .unwrap();
        if let Some(row) = rows.get(path) {
            return shikumi_derivation::dump(&row.copy(&cache)).unwrap();
        }
        let info = self
            .store
            .query_path_info(std::slice::from_ref(path))
            .await
            .unwrap()
            .pop()
            .unwrap();
        let mut bytes = Vec::new();
        self.store
            .read_nar(&info)
            .read_to_end(&mut bytes)
            .await
            .unwrap();
        bytes
    }
}

/// what a NAR of a unit's output says it was seeded with.
pub(crate) fn seeded_with(output: &str) -> &'static str {
    for tag in ["first", "second", "own", "tampered", "none"] {
        if output.contains(&format!("{tag}\n")) {
            return tag;
        }
    }
    panic!("the output names no seed: {output:?}")
}

/// units that each keep warm state of their own key, side by side: unit `n` writes the seed it
/// started from and leaves `tag`. `slow` holds the units back before they finish, and `failing`
/// names a unit that fails at once, as a broken crate beside them does.
pub(crate) struct Many {
    pub(crate) units: Vec<Unit>,
    pub(crate) keys: Vec<u8>,
    pub(crate) tag: String,
    pub(crate) slow: Option<&'static str>,
    pub(crate) failing: Option<usize>,
    /// a unit that runs until it's killed, carrying the marker it's found by.
    pub(crate) held: Option<(usize, String)>,
    pub(crate) store: common::Store,
}

impl Many {
    pub(crate) fn new(store: &common::Store, keys: &[u8], tag: &str) -> Self {
        Self {
            units: keys
                .iter()
                .map(|key| Unit {
                    name: format!("many-{key}"),
                    inputs: vec![],
                })
                .collect(),
            keys: keys.to_vec(),
            tag: tag.to_owned(),
            slow: None,
            failing: None,
            held: None,
            store: store.clone(),
        }
    }
}

impl Plan for Many {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, _inputs: &[StorePath]) -> Result<Action, String> {
        let bb = self.store.busybox_program();
        let script = if self.failing == Some(unit) {
            format!("{bb} sleep 0.2; exit 1")
        } else if let Some((_, marker)) = self.held.as_ref().filter(|(held, _)| *held == unit) {
            format!("{}={marker} {bb} sleep 1000", shikumi_testing::MARKER)
        } else {
            let wait = self
                .slow
                .map(|seconds| format!("{bb} sleep {seconds}; "))
                .unwrap_or_default();
            // it replaces its session's state only once its work is done, as rustc finalizes a
            // session only once it has finished compiling.
            format!(
                "{bb} rm -f {AT}/reads; {{ {bb} cat {AT}/state 2>/dev/null || echo none; }} > $out; \
                 echo {tag} > {AT}/state.new; {wait}{bb} mv {AT}/state.new {AT}/state; \
                 echo finished > {AT}/reads",
                tag = self.tag
            )
        };
        Ok(Action::new(
            StoreName::new(self.units[unit].name.clone()).map_err(|e| e.to_string())?,
            Family::new("test").map_err(|e| e.to_string())?,
            Work::Compile,
            Writes::Directory,
            "x86_64-linux",
            Program {
                package: self.store.busybox.clone(),
                path: "bin/busybox".to_owned(),
            },
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(in_session(&self.store, &script))))
    }

    fn warm(
        &self,
        unit: usize,
        _inputs: &[StorePath],
        _action: &Action,
        env: &BTreeMap<String, String>,
        _on_disk: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<Warm> {
        (self.failing != Some(unit)).then(|| Warm {
            key: Sha256::from_bytes([self.keys[unit]; 32]),
            bound_at: PathBuf::from(BOUND_AT),
            reads: PathBuf::from("reads"),
            env: env.clone(),
        })
    }
}

/// what each unit of a finished build of `plan` was seeded with.
pub(crate) async fn seeds_of(world: &World, built: &Built<MemoryHold>) -> Vec<&'static str> {
    let mut seeds = Vec::new();
    for unit in &built.units {
        let text = String::from_utf8_lossy(&world.nar(&unit.output).await).into_owned();
        seeds.push(seeded_with(&text));
    }
    seeds
}
