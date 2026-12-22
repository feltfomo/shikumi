//! whole builds of a workspace none of whose units lists its source, against a daemon that never
//! answers. a build that waits for the store hangs here, and one that only connects is counted.

use std::num::NonZeroUsize;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use shikumi_derivation::StoreDir;
use shikumi_engine::Choice;
use shikumi_rust::{Machine, Report, Request, Selection, TOOLCHAIN_VARIABLE, Toolchain};

/// past what any load makes a build of one crate take, so only one that waits on the daemon ends
/// here.
const HANG: Duration = Duration::from_secs(100);

/// the size of the memory filesystem each test's builds find their memory root on. it's past
/// `shikumi_state::memory::RESERVE`, which has to be free there for a build to work in memory. a
/// size only caps what's written, so it costs no memory.
const MEMORY: u64 = 4 << 30;

/// a workspace of one package in a home of its own, beside a daemon's socket nobody answers on.
struct World {
    home: PathBuf,
    daemon: UnixListener,
    owner: Option<PathBuf>,
}

impl World {
    /// `main` is the package's binary's source, for one that has a binary.
    fn new(main: Option<&str>) -> Self {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(
            home.starts_with(std::env::temp_dir()),
            "run by the test that gives it a home of its own"
        );
        let ws = home.join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn one() -> u32 {\n    1\n}\n").unwrap();
        if let Some(main) = main {
            std::fs::write(ws.join("src/main.rs"), main).unwrap();
        }
        let locked = std::process::Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&ws)
            .status()
            .unwrap();
        assert!(locked.success(), "cargo couldn't write the lockfile");
        let daemon = UnixListener::bind(home.join("daemon")).unwrap();
        daemon.set_nonblocking(true).unwrap();
        Self {
            home,
            daemon,
            owner: None,
        }
    }

    fn ws(&self) -> PathBuf {
        self.home.join("ws")
    }

    /// an owner that does nothing, for a build whose generation is an owner's to write.
    fn with_an_idle_owner(mut self) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let owner = self.home.join("owner");
        std::fs::write(&owner, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&owner, PermissionsExt::from_mode(0o755)).unwrap();
        self.owner = Some(owner);
        self
    }

    /// builds the workspace, and says how often it connected to the daemon before it returned.
    fn build(&self) -> (Option<Report>, usize) {
        let toolchain = std::env::var_os(TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let request = Request {
            manifest: self.ws().join("Cargo.toml"),
            selection: Selection::Default,
            toolchain: Toolchain::from_links(Path::new(&toolchain), &StoreDir::default()).unwrap(),
            socket: self.home.join("daemon"),
            choice: Choice::Edit,
            slots: NonZeroUsize::new(2).unwrap(),
            cores: NonZeroUsize::new(2).unwrap(),
            keep: NonZeroUsize::new(2).unwrap(),
            trace: None,
            rust_project: None,
            owner: self.owner.clone(),
            interrupt: None,
            machine: Machine::none(),
        };
        let runtime = shikumi_testing::runtime();
        let built = runtime
            .block_on(async { tokio::time::timeout(HANG, shikumi_rust::build(request)).await });
        let mut connected = 0;
        while self.daemon.accept().is_ok() {
            connected += 1;
        }
        (built.ok().map(|built| built.unwrap()), connected)
    }

    /// builds, holds the build to no connection, and says how many units ran.
    fn builds_unconnected(&self, what: &str) -> usize {
        let (built, connected) = self.build();
        assert_eq!(connected, 0, "{what} opened a connection");
        built.unwrap_or_else(|| panic!("{what} hung")).ran
    }

    fn edit(&self) {
        std::fs::write(
            self.ws().join("src/lib.rs"),
            "pub fn one() -> u32 {\n    11\n}\n",
        )
        .unwrap();
    }
}

fn at_home(test: &str) {
    let home = tempfile::tempdir().unwrap();
    shikumi_testing::passes_at_home(test, home.path(), MEMORY);
}

// neither a cold build, nor one with nothing to do, nor an edit's asks the daemon for anything
// before it returns. what the binary needs rooted is the owner's to ask for.
#[test]
fn a_build_with_no_lister_opens_no_connection() {
    at_home("a_build_with_no_lister_opens_no_connection_inside");
}

#[test]
#[ignore = "run with a home of its own by a_build_with_no_lister_opens_no_connection"]
fn a_build_with_no_lister_opens_no_connection_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new(Some("fn main() {\n    println!(\"{}\", app::one());\n}\n"))
        .with_an_idle_owner();
    assert!(world.builds_unconnected("a cold build") > 0);
    assert_eq!(world.builds_unconnected("a no-op"), 0);
    world.edit();
    assert!(world.builds_unconnected("an edit") > 0);
}

// a library is nothing the store has to hold, so with no owner to leave anything to, its builds
// still connect to nothing and leave no root.
#[test]
fn a_build_that_places_nothing_leaves_no_root_and_never_connects() {
    at_home("a_build_that_places_nothing_leaves_no_root_and_never_connects_inside");
}

#[test]
#[ignore = "run with a home of its own by a_build_that_places_nothing_leaves_no_root_and_never_connects"]
fn a_build_that_places_nothing_leaves_no_root_and_never_connects_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new(None);
    assert!(world.builds_unconnected("a cold build") > 0);
    assert_eq!(world.builds_unconnected("a no-op"), 0);
    let roots = shikumi_outputs::worktree_dir(&world.ws()).join("roots");
    assert!(roots.join("generation-1").is_symlink());
    assert!(!roots.join("root").is_symlink());
}
