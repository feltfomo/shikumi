//! what the sandbox's tests share: specs that run busybox, a fresh root, and a run bounded so one
//! that hangs fails its test rather than the suite.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use shikumi_closed::ClosedSet;
use shikumi_sandbox::{Bind, Entries, Entry, Ran, Sandbox, Spec, View};
pub(crate) use shikumi_testing::{assert_all_gone, busybox, running, runtime};

/// busybox's path as a shell command.
pub(crate) fn bb() -> String {
    busybox().to_string_lossy().into_owned()
}

/// the store path busybox is in, bound where it is.
pub(crate) fn busybox_bind() -> Bind {
    let package = shikumi_testing::busybox_package();
    Bind {
        source: package.clone(),
        target: package,
        writable: false,
    }
}

pub(crate) fn dev_null() -> Bind {
    Bind {
        source: PathBuf::from("/dev/null"),
        target: PathBuf::from("/dev/null"),
        writable: true,
    }
}

/// busybox run with `args`, given `binds` and busybox itself.
pub(crate) fn spec(args: &[&str], mut binds: Vec<Bind>) -> Spec {
    binds.push(busybox_bind());
    Spec {
        program: busybox(),
        arg0: OsString::from("busybox"),
        args: args.iter().map(OsString::from).collect(),
        env: vec![(OsString::from("PATH"), OsString::from("/path-not-set"))],
        binds,
        entries: None,
        output: None,
        sorted: Vec::new(),
        files: Vec::new(),
        dirs: vec![PathBuf::from("/build")],
        cwd: PathBuf::from("/build"),
        hostname: "localhost".to_owned(),
        uid: 1000,
        gid: 100,
        file_bytes: None,
    }
}

/// where every test's slot has its view, as the engine's has it at the store's directory.
pub(crate) const VIEW: &str = "/view";
/// a test slot's view, at [`VIEW`].
pub(crate) fn view() -> View {
    View {
        target: PathBuf::from(VIEW),
        size: std::num::NonZeroU64::new(64 << 20).unwrap(),
    }
}

shikumi_closed::closed_set! {
    /// where a test gives a program its input.
    pub(crate) enum Given {
        /// bound read-only at [`BOUND`].
        Bound,
        /// an entry of the slot's view, read-only at [`NAMED_ENTRY`] there, as the engine gives
        /// a library.
        Named,
    }
}

/// where a [`Given::Bound`] input is.
pub(crate) const BOUND: &str = "/in";
/// a [`Given::Named`] input's name in [`VIEW`], of the kind the engine gives a library.
pub(crate) const NAMED_ENTRY: &str = ".shikumi-input";

impl Given {
    /// the path the program reads the input at.
    pub(crate) fn path(self) -> String {
        match self {
            Self::Bound => BOUND.to_owned(),
            Self::Named => format!("{VIEW}/{NAMED_ENTRY}"),
        }
    }

    /// the one whose [`Given::path`] is `path`, as a child process is told it.
    pub(crate) fn at(path: &str) -> Option<Self> {
        Self::find_by(Self::path, path)
    }

    /// `spec` with `input` given this way.
    pub(crate) fn give(self, mut spec: Spec, input: PathBuf) -> Spec {
        match self {
            Self::Bound => spec.binds.push(Bind {
                source: input,
                target: PathBuf::from(BOUND),
                writable: false,
            }),
            Self::Named => {
                spec.entries = Some(Entries {
                    after: 0,
                    removed: Vec::new(),
                    added: vec![Entry {
                        name: OsString::from(NAMED_ENTRY),
                        source: input,
                    }],
                });
            }
        }
        spec
    }
}

/// busybox's shell running `script`.
pub(crate) fn shell(script: &str, binds: Vec<Bind>) -> Spec {
    spec(&["sh", "-c", script], binds)
}

/// a temporary directory with an empty `root` inside it.
pub(crate) fn root() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("root");
    std::fs::create_dir(&root).unwrap();
    (directory, root)
}

/// runs `spec` to its end, bounded so a run that hangs fails the test instead of the suite.
pub(crate) fn ran(root: &Path, spec: Spec) -> Ran {
    runtime().block_on(async {
        tokio::time::timeout(
            Duration::from_secs(60),
            Sandbox::new(root.to_owned()).slot(view()).run(spec, None),
        )
        .await
        .expect("the run ended within a minute")
        .expect("the sandbox ran")
    })
}

pub(crate) fn log(ran: &Ran) -> String {
    String::from_utf8_lossy(&ran.log).into_owned()
}

/// `spec` with `marker` in its environment, which every process it starts inherits.
pub(crate) fn marked(mut spec: Spec, marker: &str) -> Spec {
    spec.env.push((
        OsString::from(shikumi_testing::MARKER),
        OsString::from(marker),
    ));
    spec
}

/// starts the run, waits with a bound until at least `count` marked processes exist, then drops
/// the run's future.
pub(crate) fn start_and_drop(root: &Path, spec: Spec, marker: &str, count: usize) {
    runtime().block_on(async {
        let mut slot = Sandbox::new(root.to_owned()).slot(view());
        let run = slot.run(spec, None);
        tokio::pin!(run);
        let started = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                tokio::select! {
                    ended = &mut run => panic!("the run ended by itself: {ended:?}"),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                if running(marker).len() >= count {
                    break;
                }
            }
        })
        .await;
        assert!(
            started.is_ok(),
            "the program never started {count} processes: {:?}",
            running(marker)
        );
    });
}
