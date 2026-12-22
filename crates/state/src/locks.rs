//! the locks one user's builds and owners take, in one directory every generation of Shikumi
//! shares, with a memory root and without. [`Name`] is the layout, which no later version may
//! change, and docs/architecture/contracts.md has it as a table. docs/architecture/cache.md says
//! what each lock keeps from what.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use crate::StateDir;
use crate::generation;
use crate::lock::{self, Held, Lock};
use crate::memory::Root;
use crate::turns::{Shared, Turns};

shikumi_closed::closed_set! {
    /// a file in the shared lock directory. `file` is its name there, `generations` whose it is,
    /// and `taken` who takes it and how, for the contracts page's table.
    pub enum Name (file: &'static str, generations: &'static str, taken: &'static str) {
        CompileGate => {
            file: "compile.gate",
            generations: "every generation's",
            taken: "a build, shared, let go at once, before it asks for the queue",
        },
        CompileQueue => {
            file: "compile.queue",
            generations: "every generation's",
            taken: "a build, shared, while it asks for the lock",
        },
        Compile => {
            file: "compile",
            generations: "every generation's",
            taken: "a build, shared, from before its first unit to after its last",
        },
        BuildQueue => {
            file: concat!("build-", generation::name!(), ".queue"),
            generations: "this generation's",
            taken: "a build, shared, while it asks for the build lock",
        },
        Build => {
            file: concat!("build-", generation::name!()),
            generations: "this generation's",
            taken: "a build, shared, from its placement to its return; an owner, whole, for a step a build could see half made",
        },
        Upkeep => {
            file: concat!("upkeep-", generation::name!()),
            generations: "this generation's",
            taken: "an owner, whole, for all of its upkeep",
        },
    }
}

/// what binaries from before generations keep, where they look for it.
mod before {
    /// in the user's cache directory, their cache.
    pub(super) const CACHE: &str = "outputs-v1";
    /// their build lock, in the user's directory on the memory filesystem where there is one, and
    /// otherwise in their cache.
    pub(super) const BUILD: &str = ".building";
}

/// the user's locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locks {
    dir: PathBuf,
    before: Option<Before>,
}

/// where a binary from before generations has its cache and its build lock.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Before {
    cache: PathBuf,
    build: PathBuf,
}

/// the generation's build lock, held shared, which every build of the user holds from its placement
/// to its return.
#[derive(Debug)]
pub struct Building {
    _shared: Shared,
}

/// the generation's upkeep lock, held until it's dropped. every upkeep holds it throughout, so a
/// step that takes it is never beside another upkeep part way.
#[derive(Debug)]
pub struct Upkeeping {
    _held: File,
}

/// a build's compile window, open until it's dropped: the compile lock shared, and the build lock
/// of the binaries from before generations while they have a cache.
#[derive(Debug)]
pub struct Compiling {
    _compile: Shared,
    _before: Option<Shared>,
}

impl Locks {
    /// the locks of the user whose state is in `state`, on a machine with the memory root `root` if
    /// it has one. `caches` is the user's cache directory, which every generation's cache is in.
    pub fn of(state: &StateDir, root: Option<&Root>, caches: &Path) -> Self {
        let cache = caches.join(before::CACHE);
        let build = root.map_or(&*cache, Root::user).join(before::BUILD);
        Self {
            dir: state.shared_locks(),
            before: Some(Before { cache, build }),
        }
    }

    /// locks in `dir`, where no binary from before generations is, such as a test's or a measured
    /// job's own.
    pub fn at(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            before: None,
        }
    }

    pub fn file(&self, name: Name) -> PathBuf {
        self.dir.join(name.file())
    }

    /// the generation's build lock, which builds share and the upkeep takes whole only for a step a
    /// build could see half made.
    pub fn building_turns(&self) -> Turns {
        Turns::new(self.file(Name::Build), self.file(Name::BuildQueue))
    }

    /// the generation's build lock, shared, past the upkeep's step that holds it, if one does. a
    /// build takes it before it's placed. it blocks.
    pub fn building(&self) -> io::Result<Building> {
        self.building_turns()
            .share()
            .map(|shared| Building { _shared: shared })
    }

    /// the generation's upkeep lock, if no other upkeep holds it now. an owner that finds it held
    /// leaves the work to the one that holds it, so one user's owners never land at once.
    pub fn upkeep(&self) -> io::Result<Option<Upkeeping>> {
        lock::try_take(&self.file(Name::Upkeep))
            .map(|held| held.map(|held| Upkeeping { _held: held }))
    }

    /// opens a build's compile window, before its first unit starts. each file it takes calls
    /// `on_wait` as [`lock::take`] calls it. it blocks.
    ///
    /// the steps are the layout's, the same for every generation: the gate shared and let go, the
    /// queue shared, the lock shared, the queue let go. so whoever closes the gate holds every
    /// arriving build back, whatever its version.
    ///
    /// an owner from before generations looks only at its own build lock, and stops for whoever
    /// shares it. so while there's a cache of theirs, a build shares that too. the lock and its
    /// queue are made, empty, where a restart cleared them: without them such an owner, starting
    /// meanwhile, would make the lock itself, find it free and work beside the compiler.
    pub fn compiling<H: Held>(
        &self,
        on_wait: impl FnOnce(&Path) -> H + Clone,
    ) -> io::Result<Compiling> {
        drop::<Lock>(lock::share_with(
            &self.file(Name::CompileGate),
            on_wait.clone(),
        )?);
        let compile = Turns::new(self.file(Name::Compile), self.file(Name::CompileQueue))
            .share_with(on_wait.clone())?;
        let before = match &self.before {
            Some(before) if before.cache.is_dir() => {
                Some(Turns::at(&before.build).share_with(on_wait)?)
            }
            _ => None,
        };
        Ok(Compiling {
            _compile: compile,
            _before: before,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// what each file taken was, and when it was let go, in order.
    #[derive(Debug, Clone, Default)]
    struct Seen(Arc<Mutex<Vec<String>>>);

    struct Holding(Seen, String);

    impl Drop for Holding {
        fn drop(&mut self) {
            self.0.say("let go", &self.1);
        }
    }

    impl Seen {
        fn say(&self, what: &str, name: &str) {
            self.0.lock().unwrap().push(format!("{what} {name}"));
        }

        fn hook(
            &self,
        ) -> impl FnOnce(&Path) -> Box<dyn FnOnce() -> Holding + Send> + Clone + use<> {
            let seen = self.clone();
            move |path| {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                Box::new(move || {
                    seen.say("took", &name);
                    Holding(seen, name)
                })
            }
        }

        fn taken(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    // the window's steps are a contract with every other generation, in this order.
    #[test]
    fn a_window_takes_the_gate_the_queue_and_the_lock_in_the_layout_s_order() {
        let directory = tempfile::tempdir().unwrap();
        let seen = Seen::default();
        let window = Locks::at(directory.path()).compiling(seen.hook()).unwrap();
        assert_eq!(
            seen.taken(),
            [
                "took compile.gate",
                "let go compile.gate",
                "took compile.queue",
                "took compile",
                "let go compile.queue",
            ]
        );
        drop(window);
        assert_eq!(seen.taken(), ["let go compile"]);
    }

    // a closed gate holds an arriving build back before it's in the queue, so an owner that closed
    // it waits only for the windows already open.
    #[test]
    fn a_closed_gate_holds_a_build_back_from_the_queue() {
        let directory = tempfile::tempdir().unwrap();
        let locks = Locks::at(directory.path());
        let gate = lock::try_take(&locks.file(Name::CompileGate))
            .unwrap()
            .unwrap();
        let (asking, asked) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let arriving = scope.spawn(|| {
                locks.compiling(move |path: &Path| {
                    let _ = asking.send(path.to_owned());
                })
            });
            let first = asked
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap();
            assert_eq!(first, locks.file(Name::CompileGate));
            let queue = lock::try_take(&locks.file(Name::CompileQueue)).unwrap();
            assert!(queue.is_some(), "a build past a closed gate");
            drop(queue);
            assert!(asked.try_recv().is_err(), "a build past a closed gate");
            drop(gate);
            arriving.join().unwrap().unwrap();
        });
    }

    /// the locks of a user in `home`, which has a cache from before generations if `older` says so,
    /// with that user's build lock as such a binary looks at it.
    fn beside_older(home: &Path, older: bool) -> (Locks, Turns) {
        let caches = home.join("cache");
        if older {
            std::fs::create_dir_all(caches.join("outputs-v1")).unwrap();
        }
        let state = StateDir::in_state_home(&home.join("state"));
        let theirs = Turns::at(&caches.join("outputs-v1").join(".building"));
        (Locks::of(&state, None, &caches), theirs)
    }

    // an owner from before generations looks at its own build lock before each step. it finds this
    // build there in its compile window and not before or after, though the restart that cleared
    // the lock left it no file.
    #[test]
    fn an_older_owner_sees_a_build_only_in_its_window() {
        let home = tempfile::tempdir().unwrap();
        let (locks, theirs) = beside_older(home.path(), true);
        let building = locks.building().unwrap();
        assert!(
            !home.path().join("cache/outputs-v1/.building").exists(),
            "a build made an older binary's lock before its window"
        );
        let window = locks.compiling(|_: &Path| ()).unwrap();
        assert!(
            !theirs.look().unwrap().idle().unwrap(),
            "it worked beside a compiler"
        );
        drop(window);
        assert!(
            theirs.look().unwrap().idle().unwrap(),
            "it was stopped outside the window"
        );
        drop(building);
        let mut left: Vec<_> = std::fs::read_dir(home.path().join("cache/outputs-v1"))
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| (entry.file_name(), entry.metadata().unwrap().len()))
            .collect();
        left.sort();
        assert_eq!(
            left,
            [(".building".into(), 0), (".building.queue".into(), 0)],
            "a build left more in an older binary's cache than its empty lock"
        );
    }

    #[test]
    fn with_no_older_cache_a_window_makes_nothing_of_one() {
        let home = tempfile::tempdir().unwrap();
        let (locks, _) = beside_older(home.path(), false);
        drop(locks.compiling(|_: &Path| ()).unwrap());
        assert!(!home.path().join("cache").exists());
    }

    // the page's table is the layout's, row for row.
    #[test]
    fn the_contracts_page_has_every_lock() {
        let page = include_str!("../../../docs/architecture/contracts.md");
        for name in Name::ALL {
            let row = format!(
                "| `{}` | {} | {} |",
                name.file(),
                name.generations(),
                name.taken()
            );
            assert!(
                page.contains(&row),
                "docs/architecture/contracts.md lacks: {row}"
            );
        }
    }
}
