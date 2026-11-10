//! the CLI transport's holds. the CLI keeps no daemon connection between commands, so it can't
//! keep temporary roots; a hold is a directory of indirect roots instead, which dropping the hold
//! removes, and the daemon drops the dangling roots at its next collection.
//!
//! a holder killed outright never drops its hold, so its links would keep their paths alive for
//! good. each hold directory has a lock file its holder keeps locked, and the kernel releases that
//! lock when the holder dies, however it dies. the next CLI transport opened on the same work
//! directory removes every hold directory whose lock it can take. that's how a daemon treats its
//! own temporary roots, whose file's lock outlives only the process holding it: the collector
//! skips a temporary roots file whose lock it can take (`findTempRoots` in CppNix 2.35.3
//! `src/libstore/gc.cc`, and in Lix 2.95.4 and 2.96.0 `lix/libstore/gc.cc`).

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use shikumi_derivation::StorePath;

use crate::TransportError;

/// a hold's directory of root links, locked by its holder for as long as it lives.
#[derive(Debug)]
pub(crate) struct HoldDir {
    dir: tempfile::TempDir,
    _lock: File,
}

const PREFIX: &str = "shikumi-hold-";
const LOCK: &str = "lock";

impl HoldDir {
    /// a new hold directory in `work_dir`, locked before any root is made in it, so a sweep
    /// never takes one whose holder is alive.
    pub(crate) fn create(work_dir: &Path) -> Result<Self, TransportError> {
        let dir = tempfile::Builder::new()
            .prefix(PREFIX)
            .tempdir_in(work_dir)
            .map_err(TransportError::io(work_dir))?;
        let path = dir.path().join(LOCK);
        let lock = File::create(&path).map_err(TransportError::io(&path))?;
        lock.lock().map_err(TransportError::io(&path))?;
        Ok(Self { dir, _lock: lock })
    }

    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }
}

/// removes the hold directories in `work_dir` whose holder is gone, and returns them. one without
/// a lock file yet is skipped: its holder is still making it, or died before making any root.
pub(crate) fn sweep(work_dir: &Path) -> Result<Vec<PathBuf>, TransportError> {
    let entries = match std::fs::read_dir(work_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(TransportError::io(work_dir)(error)),
    };
    let mut swept = Vec::new();
    for entry in entries {
        let entry = entry.map_err(TransportError::io(work_dir))?;
        if !entry.file_name().to_string_lossy().starts_with(PREFIX) {
            continue;
        }
        let dir = entry.path();
        let path = dir.join(LOCK);
        let lock = match File::options().write(true).open(&path) {
            Ok(lock) => lock,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(TransportError::io(&path)(error)),
        };
        match lock.try_lock() {
            Ok(()) => {
                // held while the directory goes, so a holder can't be mid-way through it.
                std::fs::remove_dir_all(&dir).map_err(TransportError::io(&dir))?;
                swept.push(dir);
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(TransportError::io(&path)(error));
            }
        }
    }
    swept.sort();
    Ok(swept)
}

/// what rooting a hold's paths needs from a store: rooting a batch, and checking which of a
/// batch are still valid when that fails.
pub(crate) trait Rooting {
    /// roots `batch`, naming its links after `attempt`, which is never the same twice in a hold.
    fn root(
        &self,
        attempt: usize,
        batch: &[StorePath],
    ) -> impl Future<Output = Result<(), TransportError>> + Send;

    fn valid(
        &self,
        batch: &[StorePath],
    ) -> impl Future<Output = Result<BTreeSet<StorePath>, TransportError>> + Send;
}

/// roots each batch through `rooting`, and returns the paths it rooted. a batch that fails is
/// checked: the paths no longer valid were collected since the caller found them, so they aren't
/// held and the rest are rooted again without them. a failure that leaves every path valid is the
/// store's own, and it's the error, since reading it as "not held" would have the caller re-add or
/// skip work it shouldn't. `attempts` numbers the links, and carries on from one call to the next
/// on the same hold, so a hold that grows never reuses a link.
pub(crate) async fn root_all(
    batches: Vec<Vec<StorePath>>,
    rooting: &impl Rooting,
    attempts: &AtomicUsize,
) -> Result<Vec<StorePath>, TransportError> {
    let mut rooted = Vec::new();
    for mut batch in batches {
        while !batch.is_empty() {
            let attempt = attempts.fetch_add(1, Ordering::Relaxed) + 1;
            let Err(error) = rooting.root(attempt, &batch).await else {
                rooted.append(&mut batch);
                break;
            };
            let valid = rooting.valid(&batch).await?;
            if valid.len() == batch.len() {
                return Err(error);
            }
            batch.retain(|path| valid.contains(path));
        }
    }
    Ok(rooted)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    use super::*;

    const WORK_DIR: &str = "SHIKUMI_HOLDER_WORK_DIR";
    const SAYS: &str = "holder: ";

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// a process holding paths through the CLI transport, run by the test below: it makes a hold
    /// directory with a root link in it, says where, and waits to be killed.
    #[test]
    #[ignore = "a child process of a_killed_holder_s_roots_go_at_the_next_run"]
    fn holder() {
        let Some(work_dir) = std::env::var_os(WORK_DIR) else {
            return;
        };
        let hold = HoldDir::create(Path::new(&work_dir)).unwrap();
        std::os::unix::fs::symlink(
            "/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-held",
            hold.path().join("0"),
        )
        .unwrap();
        println!("{SAYS}{}", hold.path().display());
        std::io::stdin()
            .lock()
            .read_line(&mut String::new())
            .unwrap();
    }

    /// a holder process, killed when the test ends if it hasn't been already.
    struct Holder {
        child: Child,
        dir: PathBuf,
    }

    impl Holder {
        fn start(work_dir: &Path) -> Self {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cli::hold::tests::holder",
                    "--ignored",
                    "--nocapture",
                ])
                .env(WORK_DIR, work_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let stdout = child.stdout.take().unwrap();
            let mut holder = Self {
                child,
                dir: PathBuf::new(),
            };
            let mut stdout = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "the holder exited");
                if let Some(dir) = line.trim_end().strip_prefix(SAYS) {
                    holder.dir = PathBuf::from(dir);
                    return holder;
                }
            }
        }

        /// SIGKILL, so nothing of the holder's own runs: no drop, no cleanup.
        fn kill(&mut self) {
            self.child.kill().unwrap();
            self.child.wait().unwrap();
        }
    }

    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    // a holder killed outright never drops its hold, so its root links stay and keep their paths
    // alive until something removes them. the next run sweeps them; a live holder's stay.
    #[test]
    fn a_killed_holder_s_roots_go_at_the_next_run() {
        let work_dir = tempfile::tempdir().unwrap();
        let mut killed = Holder::start(work_dir.path());
        let live = Holder::start(work_dir.path());
        killed.kill();

        let swept = sweep(work_dir.path()).unwrap();
        assert!(
            !killed.dir.exists(),
            "the killed holder's roots are still there after the next run's sweep"
        );
        assert!(live.dir.exists(), "the sweep took a live holder's roots");
        assert_eq!(swept, vec![killed.dir.clone()]);
    }

    /// a store where `gone` was collected since the check, and every root of a batch naming it
    /// fails, or where every root fails for some other reason.
    struct Fake {
        gone: Option<StorePath>,
        broken: bool,
    }

    impl Rooting for Fake {
        async fn root(&self, _: usize, batch: &[StorePath]) -> Result<(), TransportError> {
            if self.broken {
                return Err(TransportError::Unsupported("permission denied".to_owned()));
            }
            match &self.gone {
                Some(gone) if batch.contains(gone) => {
                    Err(TransportError::Unsupported("a path isn't valid".to_owned()))
                }
                _ => Ok(()),
            }
        }

        async fn valid(&self, batch: &[StorePath]) -> Result<BTreeSet<StorePath>, TransportError> {
            Ok(batch
                .iter()
                .filter(|path| Some(*path) != self.gone.as_ref())
                .cloned()
                .collect())
        }
    }

    // a batch fails because one of its paths was collected since the check: that path isn't held
    // and the rest are. a batch that fails for any other reason, with every path still valid, is
    // an error, not a hold of nothing.
    #[test]
    fn only_a_collected_path_counts_as_not_held() {
        let (kept, gone) = (path("kept"), path("gone"));
        let collected = Fake {
            gone: Some(gone.clone()),
            broken: false,
        };
        let rooted = block_on(root_all(
            vec![vec![kept.clone(), gone]],
            &collected,
            &AtomicUsize::new(0),
        ))
        .unwrap();
        assert_eq!(rooted, vec![kept.clone()]);

        let broken = Fake {
            gone: None,
            broken: true,
        };
        let failed = block_on(root_all(vec![vec![kept]], &broken, &AtomicUsize::new(0)));
        assert!(
            matches!(&failed, Err(TransportError::Unsupported(message)) if message == "permission denied"),
            "a failure with every path still valid was taken for paths not held: {failed:?}"
        );
    }
}
