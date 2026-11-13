//! the stat cache: each file's digest, and what a reader made of its bytes on the way, kept beside
//! what `lstat` said of the file when it was hashed, so a later run rehashes only the files whose
//! stat changed. which entries are trusted, and why that's sound, is in
//! docs/explanation/architecture.md, under the context cache.
//!
//! it also owns what any cache that trusts a stat shares with it: [`Stat`] and its rule for a
//! change made in the tick a run began, [`replace`], which writes a cache file whole, [`clock`],
//! which takes a run's start, and [`sweep`], which removes what a killed process left of either.
//!
//! one cache per checkout, since inode numbers and times belong to one checkout's files. where a
//! cache lives, and which entries outlive a run, are its caller's. a file is read through a fixed
//! buffer, so a large one is never whole in memory.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use shikumi_derivation::{Hashing, Sha256};

/// a time `lstat` gives in seconds and nanoseconds, as nanoseconds.
pub fn nanos(seconds: i64, nanos: i64) -> i128 {
    i128::from(seconds) * 1_000_000_000 + i128::from(nanos)
}

/// how much of a file is in memory at once while it's hashed.
const BUFFER: usize = 64 << 10;

/// what a stat says of a file that a change to it has to change. whether the stat follows a
/// symlink is its caller's choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stat {
    size: u64,
    mtime: i128,
    ctime: i128,
    inode: u64,
    device: u64,
    mode: u32,
}

impl Stat {
    pub fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            size: metadata.size(),
            mtime: nanos(metadata.mtime(), metadata.mtime_nsec()),
            ctime: nanos(metadata.ctime(), metadata.ctime_nsec()),
            inode: metadata.ino(),
            device: metadata.dev(),
            mode: metadata.mode(),
        }
    }

    /// whether the file could have changed while, or after, it was read without its stat
    /// showing it: it was changed no earlier than `began`, when the run that read it began, or
    /// that moment isn't known.
    pub fn racy(&self, began: Option<i128>) -> bool {
        began.is_none_or(|began| self.mtime >= began || self.ctime >= began)
    }
}

/// a file as a reader of it will see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen<A> {
    /// a regular file, its digest, whether it's executable, which a store copy keeps, and what
    /// the reader derived from it.
    File {
        digest: Sha256,
        executable: bool,
        derived: A,
    },
    /// a symlink, with its target as it reads.
    Symlink { target: String },
    /// missing, a directory or anything else, or behind a directory that's a symlink: a file
    /// reached through one is outside what its checkout tracks, however its path names it.
    Absent,
}

/// what a caller derives from a file's bytes while they're hashed, kept in the file's entry, so a
/// file whose stat holds is neither hashed nor read again.
pub trait Reader {
    type Out;
    /// names what this reader derives, and how: a cache written by a reader of another name or
    /// version is read as empty, so nothing it derived is served to this one. a reader whose
    /// output changes for the same bytes changes this.
    const IDENTITY: &'static str;
    fn update(&mut self, bytes: &[u8]);
    fn finish(self) -> Self::Out;
}

/// a reader that derives nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct Nothing;

impl Reader for Nothing {
    type Out = ();
    const IDENTITY: &'static str = "nothing";
    fn update(&mut self, _: &[u8]) {}
    fn finish(self) {}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry<A> {
    stat: Stat,
    digest: Sha256,
    derived: A,
    /// when the run that hashed the file began, which the entry is judged racy against: it stays
    /// with the entry, whichever run writes the cache next, so a run that keeps an entry without
    /// hashing its file never vouches for it. none when that run couldn't tell, which leaves the
    /// entry racy.
    hashed: Option<i128>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written<A> {
    /// the checkout the entries are for, so a cache of a checkout that's gone can be told apart.
    root: String,
    /// the [`Reader::IDENTITY`] of what derived the entries' values.
    reader: String,
    files: HashMap<String, Entry<A>>,
}

/// a checkout's stat cache, loaded from `path`, keeping what `R` derives for each file.
#[derive(Debug)]
pub struct StatCache<R: Reader> {
    path: PathBuf,
    /// when this run began, from [`clock`] as its load started, before anything was stat'ed,
    /// which every entry it hashes records.
    began: Option<i128>,
    cached: Written<R::Out>,
}

/// how each file was seen, and the entries hashed afresh.
pub type Looks<A> = (Vec<Seen<A>>, Fresh<A>);

/// one file seen, and its entry when it was hashed afresh.
type Looked<A> = io::Result<(Seen<A>, Option<Entry<A>>)>;

impl<R> StatCache<R>
where
    R: Reader,
    R::Out: Clone + Serialize + DeserializeOwned + Send + Sync,
{
    /// the cache at `path` for the checkout at `root`. a cache that's missing, unreadable, for
    /// another root or for another reader starts empty: it only ever saves work. loading takes
    /// when this run began, marks the cache used beside it, and removes temporary files beside it
    /// that a process that's gone left.
    pub fn load(path: PathBuf, root: &str) -> Self {
        sweep(&path);
        let began = clock(&path).ok();
        let _ = std::fs::write(used(&path), []);
        let read = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Written<R::Out>>(&bytes).ok());
        let cached = match read {
            Some(cached) if cached.root == root && cached.reader == R::IDENTITY => cached,
            _ => Written {
                root: root.to_owned(),
                reader: R::IDENTITY.to_owned(),
                files: HashMap::new(),
            },
        };
        Self {
            path,
            began,
            cached,
        }
    }

    /// how each of `files`, relative to `root`, is seen, with what a reader `start` gives derives
    /// from a regular file's bytes, in the order given, and the entries that changed. the files
    /// are stat'ed and, where needed, read on Rayon's pool.
    pub fn see(
        &self,
        root: &Path,
        files: &[String],
        start: impl Fn(&str) -> R + Sync,
    ) -> io::Result<Looks<R::Out>> {
        let behind = behind_symlinks(root, files);
        let seen: Vec<Looked<R::Out>> = files
            .par_iter()
            .map(|file| {
                if ancestors(file).any(|directory| behind.contains(directory)) {
                    Ok((Seen::Absent, None))
                } else {
                    self.see_one(&root.join(file), file, &start)
                }
            })
            .collect();
        let mut out = Vec::with_capacity(files.len());
        let mut fresh = Fresh(Vec::new());
        for (file, result) in files.iter().zip(seen) {
            let (seen, entry) = result?;
            out.push(seen);
            if let Some(entry) = entry {
                fresh.0.push((file.clone(), entry));
            }
        }
        Ok((out, fresh))
    }

    fn see_one(&self, path: &Path, file: &str, start: &impl Fn(&str) -> R) -> Looked<R::Out> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((Seen::Absent, None));
            }
            Err(error) => return Err(error),
        };
        if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(path)?;
            return Ok((
                Seen::Symlink {
                    target: target.to_string_lossy().into_owned(),
                },
                None,
            ));
        }
        if !metadata.file_type().is_file() {
            return Ok((Seen::Absent, None));
        }
        let stat = Stat::of(&metadata);
        let executable = stat.mode & 0o100 != 0;
        if let Some(entry) = self.cached.files.get(file)
            && entry.stat == stat
            && !stat.racy(entry.hashed)
        {
            return Ok((
                Seen::File {
                    digest: entry.digest,
                    executable,
                    derived: entry.derived.clone(),
                },
                None,
            ));
        }
        let (digest, derived) = read(path, start(file))?;
        let entry = Entry {
            stat,
            digest,
            derived: derived.clone(),
            hashed: self.began,
        };
        Ok((
            Seen::File {
                digest,
                executable,
                derived,
            },
            Some(entry),
        ))
    }

    /// keeps the entry of every file `keep` says, with the fresh ones in place, and writes the
    /// cache when anything changed. a kept entry keeps the time it was hashed against, so one
    /// that was racy stays racy until a run hashes its file again. a failed write costs only the
    /// next run's hashing, so it isn't an error.
    pub fn save(mut self, keep: impl Fn(&str) -> bool, fresh: Fresh<R::Out>) {
        let before = self.cached.files.len();
        let changed = !fresh.0.is_empty();
        self.cached.files.retain(|file, _| keep(file));
        let dropped = self.cached.files.len() != before;
        self.cached.files.extend(fresh.0);
        if changed || dropped {
            let bytes = serde_json::to_vec(&self.cached).expect("the stat cache serializes");
            let _ = replace(&self.path, &bytes);
        }
    }
}

/// a file's digest and what `reader` derived from it, read through a fixed buffer.
fn read<R: Reader>(path: &Path, mut reader: R) -> io::Result<(Sha256, R::Out)> {
    let mut file = std::fs::File::open(path)?;
    let mut hashing = Hashing::new(io::sink());
    let mut buffer = vec![0; BUFFER];
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hashing.write_all(&buffer[..read])?;
        reader.update(&buffer[..read]);
    }
    let (digest, _, _) = hashing.finish();
    Ok((digest, reader.finish()))
}

/// every directory, relative to `root`, between it and `files` that isn't a real directory: a
/// symlink, or anything else. each directory is checked once, on Rayon's pool.
fn behind_symlinks<'f>(root: &Path, files: &'f [String]) -> HashSet<&'f str> {
    let directories: HashSet<&str> = files.iter().flat_map(|file| ancestors(file)).collect();
    directories
        .into_par_iter()
        .filter(|directory| {
            std::fs::symlink_metadata(root.join(directory))
                .map_or(true, |metadata| !metadata.file_type().is_dir())
        })
        .collect()
}

/// the directories a relative path is inside, nearest last: `a/b/c.nix` is inside `a` and `a/b`.
fn ancestors(file: &str) -> impl Iterator<Item = &str> {
    file.match_indices('/').map(|(at, _)| &file[..at])
}

/// the entries a run hashed afresh, for [`StatCache::save`].
#[derive(Debug)]
pub struct Fresh<A>(Vec<(String, Entry<A>)>);

impl<A> Default for Fresh<A> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<A> Fresh<A> {
    pub fn extend(&mut self, more: Fresh<A>) {
        self.0.extend(more.0);
    }

    /// how many files were hashed afresh.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// the marker beside a stat cache that its last load touches, which eviction goes by.
pub fn used(path: &Path) -> PathBuf {
    path.with_extension("used")
}

static WRITES: AtomicUsize = AtomicUsize::new(0);

mod temporary {
    shikumi_contract::closed_set! {
        /// a kind of temporary file kept beside a path, each named for the process that writes
        /// it, which [`super::sweep`] removes once that process is gone.
        Temporary {
            Replace = "tmp": "what `replace` writes, then renames over the path",
            Clock = "clock": "what `clock` writes for its time and removes",
        }
    }
}

use temporary::Temporary;

/// what a temporary file of `path`'s of `kind` is named before its process: `<name>.<kind>-`.
fn temporary_prefix(path: &Path, kind: Temporary) -> String {
    let name = path
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    format!("{name}.{kind}-")
}

/// a file beside `path` named for this process and this write, `<name>.<kind>-<pid>-<n>`.
fn temporary(path: &Path, kind: Temporary) -> PathBuf {
    let count = WRITES.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(
        "{}{}-{count}",
        temporary_prefix(path, kind),
        std::process::id()
    ))
}

/// writes `bytes` to `path` whole: to a file beside it named for this process and write,
/// `<name>.tmp-<pid>-<n>`, then renamed over it, so a reader in another process sees the old file
/// or the new one and never part of either. one left by a killed process is removed by [`sweep`].
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = temporary(path, Temporary::Replace);
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

/// the time now on the clock of the file system `path` is on: the mtime of a file written beside
/// it, under a name only this write uses, and removed. one left by a killed process is removed
/// by [`sweep`].
pub fn clock(path: &Path) -> io::Result<i128> {
    let own = temporary(path, Temporary::Clock);
    std::fs::write(&own, [])?;
    let metadata = std::fs::metadata(&own);
    let _ = std::fs::remove_file(&own);
    Ok(Stat::of(&metadata?).mtime)
}

/// removes every temporary file of `path`'s that [`replace`] or [`clock`] left in a process
/// that's gone.
pub fn sweep(path: &Path) {
    let Some(directory) = path.parent() else {
        return;
    };
    let prefixes: Vec<String> = Temporary::ALL
        .iter()
        .map(|&kind| temporary_prefix(path, kind))
        .collect();
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let owner = name
            .to_str()
            .and_then(|name| prefixes.iter().find_map(|prefix| name.strip_prefix(prefix)))
            .and_then(|rest| rest.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<i32>().ok())
            .and_then(rustix::process::Pid::from_raw);
        if owner.is_some_and(|pid| !alive(pid)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// whether a process is running: signal 0 checks it exists without sending anything, and a
/// process of another user's still exists, though it refuses the signal.
fn alive(pid: rustix::process::Pid) -> bool {
    match rustix::process::test_kill_process(pid) {
        Ok(()) => true,
        Err(error) => error == rustix::io::Errno::PERM,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use shikumi_testing::{after, peak_rss, set_mtime};

    use super::*;

    fn digest_of<A>(seen: &Seen<A>) -> Sha256 {
        match seen {
            Seen::File { digest, .. } => *digest,
            _ => panic!("a file the test wrote wasn't seen as a file"),
        }
    }

    fn now_nanos(offset: i64) -> i128 {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        i128::try_from(now).unwrap() + i128::from(offset) * 1_000_000_000
    }

    // a run's start comes from a file of its own. the marker beside the cache is shared, and a
    // run writing it after this one's write and before this one reads it back would move this
    // run's start past changes it hasn't seen. the marker here is a FIFO, so this load's write of
    // it can't finish until the other side opens it to read, which it does only after setting
    // the marker's time an hour ahead: that ordering, not timing, puts the other run's write in
    // between.
    #[test]
    fn a_run_s_start_is_its_own_whatever_another_run_writes_beside_it() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.json");
        let marker = used(&path);
        let name = CString::new(marker.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let ahead = libc::timespec {
            tv_sec: libc::time_t::try_from(now_nanos(3600) / 1_000_000_000).unwrap(),
            tv_nsec: 0,
        };
        let other = std::thread::spawn({
            let marker = marker.clone();
            move || {
                let times = [ahead, ahead];
                // SAFETY: `name` is a NUL-terminated path and `times` two timespecs, both alive
                // for the call; utimensat sets times by path without opening the FIFO.
                let set =
                    unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), times.as_ptr(), 0) };
                assert_eq!(set, 0, "{}", io::Error::last_os_error());
                let mut drained = Vec::new();
                std::fs::File::open(&marker)
                    .unwrap()
                    .read_to_end(&mut drained)
                    .unwrap();
            }
        });
        let cache = StatCache::<Nothing>::load(path, "/");
        other.join().unwrap();
        let began = cache.began.expect("the load found when it began");
        assert!(
            began < now_nanos(60),
            "the run took its start from a marker another run wrote: {began}"
        );
    }

    /// rewrites the cache at `path` as if the run that hashed every entry began `began` seconds
    /// from now: what a test needs to say which side of its files' changes the hashing falls on,
    /// since it can't set a file's ctime.
    fn hashed(path: &Path, began: i64) {
        let mut cache: Written<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for entry in cache.files.values_mut() {
            entry.hashed = Some(now_nanos(began));
        }
        std::fs::write(path, serde_json::to_vec(&cache).unwrap()).unwrap();
    }

    fn load(path: &Path, root: &str) -> StatCache<Nothing> {
        StatCache::load(path.to_owned(), root)
    }

    fn see(
        cache: &StatCache<Nothing>,
        root: &Path,
        files: &[String],
    ) -> (Vec<Seen<()>>, Fresh<()>) {
        cache.see(root, files, |_| Nothing).unwrap()
    }

    // a cache written after the files were last changed trusts their stat and reads nothing.
    #[test]
    fn a_hit_hashes_nothing_and_an_edit_is_hashed_again() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let files = vec!["a.nix".to_owned(), "b.nix".to_owned()];
        std::fs::write(root.path().join("a.nix"), "1").unwrap();
        std::fs::write(root.path().join("b.nix"), "2").unwrap();
        let path = cache.path().join("stat.json");
        let first = load(&path, "/root");
        let (seen, fresh) = see(&first, root.path(), &files);
        assert_eq!(fresh.len(), 2);
        first.save(|_| true, fresh);
        hashed(&path, 1);

        let (again, fresh) = see(&load(&path, "/root"), root.path(), &files);
        assert_eq!(again, seen);
        assert!(fresh.is_empty(), "a hit rehashed {:?}", fresh.0);

        std::fs::write(root.path().join("b.nix"), "3").unwrap();
        let (edited, fresh) = see(&load(&path, "/root"), root.path(), &files);
        assert_eq!(fresh.len(), 1);
        assert_eq!(edited[0], seen[0]);
        assert_ne!(edited[1], seen[1]);
    }

    /// a cache that holds `a.nix`'s current stat beside a digest of other content, which is what
    /// a same-size write in the tick a run read the file leaves behind: every stat field matches.
    /// the entry was hashed by a run that began at `hashed`, or by default in the tick the file
    /// was written. a test can't make a real write keep ctime, so it writes that cache itself.
    fn stale(root: &Path, cache: &Path, hashed: Option<i128>) -> (Vec<String>, PathBuf, Sha256) {
        let files = vec!["a.nix".to_owned()];
        std::fs::write(root.join("a.nix"), "bbbb").unwrap();
        let stat = Stat::of(&std::fs::symlink_metadata(root.join("a.nix")).unwrap());
        let old = Sha256::digest(b"aaaa");
        let cached = Written {
            root: "/root".to_owned(),
            reader: Nothing::IDENTITY.to_owned(),
            files: HashMap::from([(
                "a.nix".to_owned(),
                Entry {
                    stat,
                    digest: old,
                    derived: (),
                    hashed: Some(hashed.unwrap_or(stat.mtime)),
                },
            )]),
        };
        let path = cache.join("stat.json");
        std::fs::write(&path, serde_json::to_vec(&cached).unwrap()).unwrap();
        (files, path, old)
    }

    // hashed by a run that began in the same tick as the file's last change, the entry is racily
    // clean and its file is hashed again, so the edit is seen. the cache was written a tick later,
    // which is the blind spot of Git's rule: it judges an entry by when its index was written.
    #[test]
    fn an_edit_in_the_tick_the_run_read_the_file_is_caught_though_the_cache_is_later() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let (files, path, old) = stale(root.path(), cache.path(), None);
        set_mtime(&path, SystemTime::now() + Duration::from_secs(1));
        let (seen, _) = see(&load(&path, "/root"), root.path(), &files);
        assert_ne!(
            digest_of(&seen[0]),
            old,
            "an entry hashed in the tick its file was rewritten was trusted"
        );
    }

    // the control: the same entry hashed by a run that began well after the file changed is
    // trusted, so the racy rule is what caught the edit above, not a stat that differed.
    #[test]
    fn an_entry_hashed_after_its_file_changed_is_trusted() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let (files, path, old) = stale(root.path(), cache.path(), Some(now_nanos(1)));
        let (seen, fresh) = see(&load(&path, "/root"), root.path(), &files);
        assert_eq!(digest_of(&seen[0]), old);
        assert!(fresh.is_empty());
    }

    // a run that keeps a racy entry without hashing its file, since it saw only part of the set,
    // and writes the cache for an entry it did hash, leaves the racy one judged as it was: a
    // later run hashes the file, rather than trusting the stale digest because the cache is new.
    #[test]
    fn a_run_that_keeps_a_racy_entry_unseen_never_vouches_for_it() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let (mut files, path, old) = stale(root.path(), cache.path(), None);
        std::fs::write(root.path().join("b.nix"), "b").unwrap();
        files.push("b.nix".to_owned());
        // the partial run begins strictly after the rewrite, as a later command does.
        after(&root.path().join("a.nix"), cache.path());
        let partial = load(&path, "/root");
        let (_, fresh) = see(&partial, root.path(), &files[1..]);
        assert_eq!(fresh.len(), 1);
        partial.save(|_| true, fresh);
        let (seen, _) = see(&load(&path, "/root"), root.path(), &files);
        assert_ne!(
            digest_of(&seen[0]),
            old,
            "a run that never hashed a racy file vouched for its stale digest"
        );
    }

    // a file whose index entry Git still holds, in a directory since replaced by a symlink to one
    // outside the repository, would otherwise be read from wherever the symlink points, a symlink
    // there included.
    #[test]
    fn a_file_behind_a_symlinked_directory_is_absent_even_when_it_is_a_symlink() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("docs")).unwrap();
        std::fs::write(outside.path().join("x.nix"), "\"outside\"").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", outside.path().join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("docs/sub")).unwrap();
        std::fs::create_dir_all(root.path().join("app/real")).unwrap();
        std::fs::write(root.path().join("app/real/y.nix"), "1").unwrap();
        let files: Vec<String> = ["docs/sub/x.nix", "docs/sub/link", "app/real/y.nix"]
            .map(str::to_owned)
            .into();
        let (seen, _) = see(&load(&cache.path().join("s"), "/r"), root.path(), &files);
        assert_eq!(seen[..2], [Seen::Absent, Seen::Absent]);
        assert!(matches!(seen[2], Seen::File { .. }));
    }

    #[test]
    fn a_symlink_is_its_target_and_a_directory_or_a_missing_file_is_absent() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("real.nix"), "x").unwrap();
        std::os::unix::fs::symlink("real.nix", root.path().join("link.nix")).unwrap();
        std::fs::create_dir(root.path().join("dir.nix")).unwrap();
        let files: Vec<String> = ["link.nix", "dir.nix", "gone.nix", "real.nix"]
            .map(str::to_owned)
            .into();
        let (seen, _) = see(&load(&cache.path().join("s"), "/r"), root.path(), &files);
        assert_eq!(
            seen[..3],
            [
                Seen::Symlink {
                    target: "real.nix".to_owned()
                },
                Seen::Absent,
                Seen::Absent
            ]
        );
        assert!(matches!(seen[3], Seen::File { .. }));
    }

    #[test]
    fn a_cache_for_another_checkout_is_not_read() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let files = vec!["a.nix".to_owned()];
        std::fs::write(root.path().join("a.nix"), "1").unwrap();
        let path = cache.path().join("stat.json");
        let first = load(&path, "/one");
        let (_, fresh) = see(&first, root.path(), &files);
        first.save(|_| true, fresh);
        hashed(&path, 1);
        let (_, fresh) = see(&load(&path, "/two"), root.path(), &files);
        assert_eq!(fresh.len(), 1);
    }

    // a command that reads only part of the keyed set leaves the other files' entries for the next
    // command, which would otherwise hash them all again.
    #[test]
    fn a_run_that_reads_part_of_the_set_keeps_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let all: Vec<String> = ["plan.nix", "project.nix"].map(str::to_owned).into();
        for file in &all {
            std::fs::write(root.path().join(file), file).unwrap();
        }
        let path = cache.path().join("stat.json");
        let first = load(&path, "/root");
        let (_, fresh) = see(&first, root.path(), &all);
        first.save(|_| true, fresh);
        hashed(&path, 1);
        let partial = load(&path, "/root");
        let (_, fresh) = see(&partial, root.path(), &all[..1]);
        let tracked = |file: &str| all.iter().any(|kept| kept == file);
        partial.save(tracked, fresh);
        let (_, fresh) = see(&load(&path, "/root"), root.path(), &all);
        assert!(fresh.is_empty(), "rehashed {:?}", fresh.0);
        // a file Git no longer tracks loses its entry.
        load(&path, "/root").save(|file| file == "plan.nix", Fresh::default());
        hashed(&path, 2);
        let (_, fresh) = see(&load(&path, "/root"), root.path(), &all);
        assert_eq!(fresh.len(), 1);
    }

    /// counts the bytes it was given, as a reader deriving something from a file would.
    struct Counting(u64);

    impl Reader for Counting {
        type Out = u64;
        const IDENTITY: &'static str = "counting 1";
        fn update(&mut self, bytes: &[u8]) {
            self.0 += bytes.len() as u64;
        }
        fn finish(self) -> u64 {
            self.0
        }
    }

    /// what [`Counting`] would derive if it were changed to count something else: another identity.
    struct Recounting;

    impl Reader for Recounting {
        type Out = u64;
        const IDENTITY: &'static str = "counting 2";
        fn update(&mut self, _: &[u8]) {}
        fn finish(self) -> u64 {
            0
        }
    }

    // what a reader derived is kept with the entry, so a hit gives it back without the file being
    // read again; a reader of another identity never gets it, however the file's stat holds.
    #[test]
    fn what_a_reader_derived_comes_back_only_to_the_same_reader() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let files = vec!["a.rs".to_owned()];
        std::fs::write(root.path().join("a.rs"), "12345").unwrap();
        let path = cache.path().join("stat.json");
        let first = StatCache::<Counting>::load(path.clone(), "/root");
        let (seen, fresh) = first.see(root.path(), &files, |_| Counting(0)).unwrap();
        assert!(matches!(seen[0], Seen::File { derived: 5, .. }));
        first.save(|_| true, fresh);
        hashed(&path, 1);
        let (seen, fresh) = StatCache::<Counting>::load(path.clone(), "/root")
            .see(root.path(), &files, |_| -> Counting {
                panic!("a file whose stat held was read again")
            })
            .unwrap();
        assert!(fresh.is_empty());
        assert!(matches!(seen[0], Seen::File { derived: 5, .. }));
        let (seen, fresh) = StatCache::<Recounting>::load(path, "/root")
            .see(root.path(), &files, |_| Recounting)
            .unwrap();
        assert_eq!(
            fresh.len(),
            1,
            "another reader was served this one's values"
        );
        assert!(matches!(seen[0], Seen::File { derived: 0, .. }));
    }

    // a temporary file a killed writer left beside the cache goes at the next load, and a live
    // process's doesn't, nor another file's.
    #[test]
    fn a_dead_writer_s_temporary_file_is_swept_and_a_live_one_s_kept() {
        let cache = tempfile::tempdir().unwrap();
        let path = cache.path().join("stat.json");
        // 2^22 + 1 is above Linux's largest pid, so no process has it.
        let dead = cache
            .path()
            .join(format!("stat.json.tmp-{}-0", (1 << 22) + 1));
        let live = cache
            .path()
            .join(format!("stat.json.tmp-{}-0", std::process::id()));
        let other = cache
            .path()
            .join(format!("other.json.tmp-{}-0", (1 << 22) + 1));
        for file in [&dead, &live, &other] {
            std::fs::write(file, "x").unwrap();
        }
        load(&path, "/root");
        assert!(!dead.exists(), "a dead writer's temporary file was left");
        assert!(live.exists() && other.exists());
    }

    // a file far larger than the buffer is hashed through it: the process's peak memory grows by
    // nowhere near the file's size. the file is sparse, so writing it costs no disk.
    #[test]
    fn a_large_file_is_hashed_without_being_held_in_memory() {
        const SIZE: u64 = 64 << 20;
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::fs::File::create(root.path().join("big.bin"))
            .unwrap()
            .set_len(SIZE)
            .unwrap();
        let before = peak_rss();
        let (seen, _) = see(
            &load(&cache.path().join("s"), "/r"),
            root.path(),
            &["big.bin".to_owned()],
        );
        let grown = peak_rss().saturating_sub(before);
        assert!(matches!(seen[0], Seen::File { .. }));
        assert!(
            grown < SIZE / 8,
            "hashing a {SIZE}-byte file raised the peak by {grown} bytes"
        );
    }
}
