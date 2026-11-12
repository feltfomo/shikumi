//! the owned sandbox's part of an engine's work directory: where each run's directory, each slot's
//! view, each running engine's lock and each jobserver lie, and the `<pid>-<n>` names that say
//! which engine made an entry. it's the one place that layout is written and read, so the engine
//! that makes an entry and the sweep that removes an ended engine's agree on it.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// an entry of one engine's: the engine's process, and the entry's number in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Named {
    pid: u32,
    number: u64,
}

impl Named {
    fn mine(number: u64) -> Self {
        Self {
            pid: std::process::id(),
            number,
        }
    }

    fn name(self) -> String {
        format!("{}-{}", self.pid, self.number)
    }

    fn parse(name: &str) -> Option<Self> {
        let (pid, number) = name.split_once('-')?;
        Some(Self {
            pid: pid.parse().ok()?,
            number: number.parse().ok()?,
        })
    }
}

/// a jobserver's file name is this, then its [`Named`] name.
const JOBSERVER: &str = "jobserver-";

#[derive(Debug, Clone)]
pub(crate) struct WorkDir {
    root: PathBuf,
}

impl WorkDir {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// where each run's directory is made.
    fn staging(&self) -> PathBuf {
        self.root.join("staging")
    }

    /// where each slot's store view is made, beside the run directories rather than among them,
    /// so whatever walks those finds only runs.
    fn slots(&self) -> PathBuf {
        self.root.join("slots")
    }

    /// where each running engine holds its lock, by its process.
    fn owners(&self) -> PathBuf {
        self.root.join("owners")
    }

    fn owner(&self, pid: u32) -> PathBuf {
        self.owners().join(pid.to_string())
    }

    /// this engine's run directory `number`.
    pub(crate) fn run_dir(&self, number: u64) -> PathBuf {
        self.staging().join(Named::mine(number).name())
    }

    /// this engine's slot view `number`.
    pub(crate) fn view(&self, number: u64) -> PathBuf {
        self.slots().join(Named::mine(number).name())
    }

    /// this engine's jobserver `number`, in the work directory itself.
    pub(crate) fn jobserver(&self, number: u64) -> PathBuf {
        let name = format!("{JOBSERVER}{}", Named::mine(number).name());
        self.root.join(name)
    }

    /// takes `pid`'s lock, a shared lock on its file in the owners' directory, held for the
    /// engine's life: the kernel drops it when the process ends, however it ends, so a later
    /// engine knows the entries named for that process are left over.
    pub(crate) fn claim(&self, pid: u32) -> io::Result<File> {
        std::fs::create_dir_all(self.owners())?;
        let path = self.owner(pid);
        loop {
            let file = File::options().create(true).append(true).open(&path)?;
            file.lock_shared()?;
            // a sweep removes an ended engine's lock file while it holds that lock, so a lock
            // taken meanwhile is on a file no other engine will find: it's taken again on the
            // file at the path now.
            if is_at(&file, &path)? {
                return Ok(file);
            }
        }
    }

    /// every entry named for an engine, by the engine's process: run directories, views and
    /// jobservers.
    fn entries(&self) -> Vec<(u32, PathBuf)> {
        let mut found = Vec::new();
        for (directory, prefix) in [
            (self.staging(), ""),
            (self.slots(), ""),
            (self.root.clone(), JOBSERVER),
        ] {
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let named = name
                    .to_str()
                    .and_then(|name| name.strip_prefix(prefix))
                    .and_then(Named::parse);
                if let Some(named) = named {
                    found.push((named.pid, entry.path()));
                }
            }
        }
        found
    }

    /// removes every entry named for a process whose engine has ended, but `me`: one whose lock
    /// can be taken alone has no engine holding it. a lock is the test, not whether the pid is
    /// alive, since a pid is reused and an engine in another pid namespace has one this process
    /// can't see. a removal that fails leaves scratch for the next engine, nothing a build reads.
    pub(crate) fn sweep(&self, me: u32) {
        self.sweep_with(me, |_| {});
    }

    /// [`WorkDir::sweep`], calling `between` with each ended engine's pid once it's found ended
    /// and before its entries go.
    fn sweep_with(&self, me: u32, mut between: impl FnMut(u32)) {
        let mut by_engine: std::collections::BTreeMap<u32, Vec<PathBuf>> = Default::default();
        for (pid, path) in self.entries() {
            if pid != me {
                by_engine.entry(pid).or_default().push(path);
            }
        }
        for (pid, entries) in by_engine {
            // the ended engine's lock is taken, and made if it's gone, and held until its entries
            // and its file are: an engine starting under the same pid meanwhile waits for it, and
            // then finds its lock on a file that's gone, see [`WorkDir::claim`].
            let lock = self.owner(pid);
            let held = File::options().create(true).append(true).open(&lock);
            let Ok(held) = held.and_then(|file| file.try_lock().map(|()| file).map_err(Into::into))
            else {
                continue;
            };
            between(pid);
            for entry in entries {
                let _ = shikumi_sandbox::remove_tree(&entry);
            }
            let _ = std::fs::remove_file(&lock);
            drop(held);
        }
    }
}

/// whether `file` is the file at `path` now.
fn is_at(file: &File, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata()?;
    match std::fs::metadata(path) {
        Ok(now) => Ok(now.dev() == held.dev() && now.ino() == held.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // an entry's name is written and read in one place, and a name that isn't an engine's is
    // nobody's.
    #[test]
    fn an_entry_s_name_reads_back_as_written() {
        let named = Named {
            pid: 4_194_304,
            number: u64::MAX,
        };
        assert_eq!(Named::parse(&named.name()), Some(named));
        for other in ["4194304", "x-1", "1-x", "-1", "1-", "jobserver-1-2"] {
            assert_eq!(Named::parse(other), None, "{other}");
        }
    }

    // a pid an ended engine had is reused by a new engine while a sweep removes the ended one's
    // entries: the new engine's lock and entries have to come through, and a third engine has to
    // see the new one as running. the new engine starts at the one moment it can hurt, between
    // the sweep finding the pid ended and the sweep taking its entries.
    #[test]
    fn a_new_engine_under_an_ended_one_s_pid_survives_the_sweep() {
        let directory = tempfile::tempdir().unwrap();
        let work = WorkDir::new(directory.path().join("work"));
        let reused = 4_999_998;
        let left = work.staging().join(
            Named {
                pid: reused,
                number: 0,
            }
            .name(),
        );
        std::fs::create_dir_all(&left).unwrap();
        let new_entry = work.staging().join(
            Named {
                pid: reused,
                number: 7,
            }
            .name(),
        );
        let (started, claimed) = std::sync::mpsc::channel();
        let mut new_engine = None;
        // the sweeping engine claims its own pid first, as every engine does.
        let _sweeper = work.claim(1).unwrap();
        work.sweep_with(1, |pid| {
            assert_eq!(pid, reused);
            let (work, new_entry, started) = (work.clone(), new_entry.clone(), started.clone());
            new_engine = Some(std::thread::spawn(move || {
                let lock = work.claim(reused).unwrap();
                std::fs::create_dir_all(&new_entry).unwrap();
                let _ = started.send(());
                lock
            }));
            // a new engine that isn't held back has claimed its pid and made its entry by now; one
            // that is waits for the sweep, which goes on.
            let _ = claimed.recv_timeout(std::time::Duration::from_millis(500));
        });
        let lock = new_engine
            .expect("the sweep found the ended engine")
            .join()
            .unwrap();
        assert!(!left.exists(), "the ended engine's entry stayed");
        assert!(
            is_at(&lock, &work.owner(reused)).unwrap(),
            "the new engine holds a lock no later engine can see"
        );
        work.sweep(2);
        assert!(
            new_entry.exists(),
            "a later sweep took the running engine's entry"
        );
    }
}
