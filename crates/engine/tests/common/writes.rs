//! what's written under a test's directories, in the order the kernel saw it. a test that holds a
//! compiler open drains this once the compiler has started and again before it lets it go, and has
//! exactly what was written beside it. each event is queued by the write itself, so no clock is
//! compared.

use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use rustix::fs::inotify::{self, CreateFlags, ReadFlags, Reader, WatchFlags};

/// a watch over every directory below its roots, but for those it skips.
#[derive(Debug)]
pub(crate) struct Writes {
    queue: OwnedFd,
    watched: HashMap<i32, PathBuf>,
    roots: Vec<PathBuf>,
    skipped: Vec<PathBuf>,
}

impl Writes {
    pub(crate) fn under(roots: &[&Path], skipped: &[&Path]) -> Self {
        let queue = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
        let owned = |paths: &[&Path]| paths.iter().map(|path| path.to_path_buf()).collect();
        let mut writes = Self {
            queue,
            watched: HashMap::new(),
            roots: owned(roots),
            skipped: owned(skipped),
        };
        writes.taken();
        writes
    }

    /// what was written since this was last asked, each path once. a directory made meanwhile is
    /// itself a write, and what's written in it is seen from here on.
    pub(crate) fn taken(&mut self) -> Vec<PathBuf> {
        let mut taken = Vec::new();
        let mut buffer = vec![MaybeUninit::uninit(); 64 << 10];
        let mut reader = Reader::new(&self.queue, &mut buffer);
        loop {
            let event = match reader.next() {
                Ok(event) => event,
                Err(rustix::io::Errno::AGAIN) => break,
                Err(error) => panic!("reading what was written: {error}"),
            };
            assert!(
                !event.events().contains(ReadFlags::QUEUE_OVERFLOW),
                "more was written than the watch's queue holds"
            );
            if event.events().contains(ReadFlags::IGNORED) {
                continue;
            }
            let mut path = self.watched[&event.wd()].clone();
            if let Some(name) = event.file_name() {
                path.push(name.to_str().unwrap());
            }
            if !self.skips(&path) && !taken.contains(&path) {
                taken.push(path);
            }
        }
        for root in self.roots.clone() {
            self.watch(&root);
        }
        taken
    }

    fn skips(&self, path: &Path) -> bool {
        self.skipped.iter().any(|skipped| path.starts_with(skipped))
    }

    fn watch(&mut self, dir: &Path) {
        if self.skips(dir) {
            return;
        }
        let writes = WatchFlags::CREATE
            | WatchFlags::MODIFY
            | WatchFlags::ATTRIB
            | WatchFlags::DELETE
            | WatchFlags::MOVE;
        // one that's gone since it was listed has nothing to watch.
        let Ok(watch) = inotify::add_watch(&self.queue, dir, writes | WatchFlags::ONLYDIR) else {
            return;
        };
        self.watched.insert(watch, dir.to_owned());
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                self.watch(&entry.path());
            }
        }
    }
}
