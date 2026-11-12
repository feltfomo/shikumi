//! what the sandbox's test binaries share: specs that run busybox, a fresh root, and a run bounded
//! so one that hangs fails its test rather than the suite.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use shikumi_sandbox::{Bind, Ran, Sandbox, Spec};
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
        files: Vec::new(),
        dirs: vec![PathBuf::from("/build")],
        cwd: PathBuf::from("/build"),
        hostname: "localhost".to_owned(),
        uid: 1000,
        gid: 100,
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
            Sandbox::new(root.to_owned())
                .slot(Vec::new())
                .run(spec, None),
        )
        .await
        .expect("the run ended within a minute")
        .expect("the sandbox ran")
    })
}

/// the part of `stdout` from `prefix` on, in the first line that holds it. a child test's line can
/// follow its own test header on one line: libtest writes the header before a test's output when it
/// runs one test thread, as on one CPU.
pub(crate) fn line_from<'a>(stdout: &'a str, prefix: &str) -> Option<&'a str> {
    stdout
        .lines()
        .find_map(|line| line.find(prefix).map(|at| &line[at..]))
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
        let mut slot = Sandbox::new(root.to_owned()).slot(Vec::new());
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
