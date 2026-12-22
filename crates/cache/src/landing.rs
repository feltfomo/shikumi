//! the owner's landing of front-tier copies in the disk tier, and the directory each writer makes a
//! copy, a link or a lease in before its rename. docs/architecture/cache.md#landing says the order
//! a landing goes in and what a crash leaves.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use shikumi_derivation::{Hashing, StorePath};
use shikumi_parallel::rayon::prelude::*;
use shikumi_state::{Database, lock};

use crate::index::{CacheRead, CacheWrite};
use crate::lease::{leased, releasing};
use crate::names::{put_named, sync_names};
use crate::sweep::remove;
use crate::{CacheDir, CacheError, Cached, CopyStats};

/// one writer's own directory in the cache's landing directory, where it makes what it then
/// renames to a stable name or into the leases. what's still in it when the writer is done goes
/// with it. docs/architecture/cache.md#landing says how its lock keeps the sweep out of it.
#[derive(Debug)]
pub(crate) struct Writing {
    dir: PathBuf,
    _held: File,
}

impl Writing {
    pub(crate) fn new(cache: &CacheDir) -> io::Result<Self> {
        cache.make()?;
        let _making = lock::share(&cache.landing_lock())?;
        let dir = cache.landing().join(shikumi_state::unique_name(""));
        std::fs::create_dir(&dir)?;
        let held = File::open(&dir)?;
        held.lock()?;
        Ok(Self { dir, _held: held })
    }

    /// a temporary name in the writer's directory.
    pub(crate) fn join(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        // what a writer left is the sweep's once its lock is gone.
        let _ = remove(&self.dir);
    }
}

/// what landing one path came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Landing {
    /// its copy is at its stable name, recorded. no lease names `front`, the copy it came from,
    /// and no build can read it there any more, so the caller removes it. `synced` is how many of
    /// the copy's files and directories were synced before its name. it says the landing reached
    /// each one's sync, not that the kernel wrote it.
    Landed { front: PathBuf, synced: usize },
    /// it had landed already, a later build's copy replaced the one asked for, or a live build's
    /// lease names it, so it stays in the front tier for a later landing.
    Nothing,
    /// its front-tier copy doesn't hold its recorded stats or the hash it's addressed with, so
    /// it's forgotten, and its unit runs again where a build wants it.
    Changed,
    /// the disk tier's filesystem, at the cache's root, has no room for it. it stays in the front
    /// tier.
    Full(PathBuf),
}

/// what a batch's landing came to: each path's, in the order asked, and the landing directory a
/// whole-filesystem sync ran over, none when every copy was synced on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Landed {
    pub(crate) each: Vec<Landing>,
    pub(crate) whole_filesystem: Option<PathBuf>,
}

#[cfg(test)]
shikumi_closed::closed_set! {
    /// where a landing stopped, in a test of what a crash there leaves.
    pub(crate) enum Stop {
        Copied,
        Renamed,
    }
}

/// lands each of `paths` whose row still names a front-tier copy in the disk tier, as one batch,
/// returning what each came to in `paths`' order. a path is recorded landed only once its checked
/// copy and the names directory are synced, and what a crash leaves the sweep removes, as
/// docs/architecture/cache.md says.
pub(crate) fn land(
    cache: &CacheDir,
    database: &Database,
    paths: &[StorePath],
) -> Result<Landed, CacheError> {
    land_until(cache, database, paths, None)
}

/// what checking and copying one path's front-tier copy came to.
enum Copied {
    /// the checked copy, under its temporary name, and how many of its files and directories
    /// were synced.
    To(PathBuf, usize),
    Changed,
    Full,
}

fn land_until(
    cache: &CacheDir,
    database: &Database,
    paths: &[StorePath],
    #[cfg(test)] stop: Option<Stop>,
    #[cfg(not(test))] _stop: Option<()>,
) -> Result<Landed, CacheError> {
    let mut landings = vec![Landing::Nothing; paths.len()];
    let done = |each: Vec<Landing>| Landed {
        each,
        whole_filesystem: None,
    };
    cache.make().map_err(CacheError::io(cache.root()))?;
    // taken in one order, so two owners never wait on each other's.
    let mut locking: Vec<&StorePath> = paths.iter().collect();
    locking.sort();
    locking.dedup();
    let _locked = locking
        .into_iter()
        .map(|path| {
            lock::take(&cache.lock(path), |_| {}).map_err(CacheError::io(&cache.lock(path)))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let rows = database.read(|read| read.cached(paths))?;
    // checked again before the rename, under the leases' lock. this read spares the copy.
    let leased = leased(cache).map_err(CacheError::io(&cache.leases()))?;
    let landing: Vec<(usize, &Cached, &PathBuf)> = paths
        .iter()
        .enumerate()
        .filter_map(|(at, path)| {
            let row = rows.get(path)?;
            let front = row.front.as_ref()?;
            (!leased.contains(path.base_name())).then_some((at, row, front))
        })
        .collect();
    let temporary = Writing::new(cache).map_err(CacheError::io(&cache.landing()))?;
    let copied = landing
        .par_iter()
        .map(|(_, row, front)| {
            if !row.stats.hold(front) {
                return Ok(Copied::Changed);
            }
            let copy = temporary.join(&shikumi_state::unique_name(&format!(
                "{}.",
                row.path.base_name()
            )));
            // a copy that holds its hash is synced here, in its own thread, before anything
            // names it.
            let synced = copy_hashing(front, &copy)
                .and_then(|hash| (hash == row.nar_hash).then(|| sync_copy(&copy)).transpose());
            match synced {
                Ok(Some(synced)) => Ok(Copied::To(copy, synced)),
                Ok(None) => remove(&copy)
                    .map(|()| Copied::Changed)
                    .map_err(CacheError::io(&copy)),
                Err(error) => {
                    let _ = remove(&copy);
                    if error.raw_os_error() == Some(libc::ENOSPC) {
                        return Ok(Copied::Full);
                    }
                    Err(CacheError::io(front)(error))
                }
            }
        })
        .collect::<Vec<Result<Copied, CacheError>>>();
    let mut changed = Vec::new();
    let mut checked = Vec::new();
    let mut failed = None;
    for ((at, row, front), copied) in landing.into_iter().zip(copied) {
        match copied {
            Ok(Copied::To(copy, synced)) => checked.push((at, row, front, copy, synced)),
            Ok(Copied::Changed) => {
                changed.push(row.path.clone());
                landings[at] = Landing::Changed;
            }
            Ok(Copied::Full) => landings[at] = Landing::Full(cache.root().to_owned()),
            Err(error) => failed = failed.or(Some(error)),
        }
    }
    if let Some(error) = failed {
        // the sweep takes the checked copies' temporary names.
        return Err(error);
    }
    if !changed.is_empty() {
        database.write(move |write| write.forget_cached(&changed))?;
    }
    if checked.is_empty() {
        return Ok(done(landings));
    }
    #[cfg(test)]
    if stop == Some(Stop::Copied) {
        return Ok(done(landings));
    }
    let landed: Vec<(usize, PathBuf, usize)> = releasing(cache, |leased| {
        let mut put = Vec::with_capacity(checked.len());
        for (at, row, front, copy, synced) in &checked {
            if leased.contains(row.path.base_name()) {
                remove(copy).map_err(CacheError::io(copy))?;
                continue;
            }
            let named = cache.named(&row.path);
            put_named(copy, &named).map_err(CacheError::io(&named))?;
            put.push((*at, row.path.clone(), (*front).clone(), named, *synced));
        }
        #[cfg(test)]
        if stop == Some(Stop::Renamed) {
            return Ok(Vec::new());
        }
        if !put.is_empty() {
            sync_names(cache).map_err(CacheError::io(&cache.names()))?;
        }
        let stats = put
            .par_iter()
            .map(|(_, _, _, named, _)| CopyStats::of(named).map_err(CacheError::io(named)))
            .collect::<Result<Vec<_>, _>>()?;
        let recording: Vec<(StorePath, PathBuf, CopyStats)> = put
            .iter()
            .zip(stats)
            .map(|((_, path, front, _, _), stats)| (path.clone(), front.clone(), stats))
            .collect();
        #[cfg(test)]
        durable::note("recorded");
        let recorded = database.write(move |write| {
            recording
                .iter()
                .map(|(path, front, stats)| write.land_cached(path, front, stats))
                .collect::<Result<Vec<bool>, _>>()
        })?;
        Ok(put
            .into_iter()
            .zip(recorded)
            .filter(|(_, recorded)| *recorded)
            .map(|((at, _, front, _, synced), _)| (at, front, synced))
            .collect::<Vec<_>>())
    })?;
    for (at, front, synced) in landed {
        landings[at] = Landing::Landed { front, synced };
    }
    Ok(done(landings))
}

/// syncs every file and directory of the copy at `copy`, deepest first, and returns how many it
/// synced. a symlink has nothing of its own to sync, so the directory holding it is synced.
/// docs/architecture/cache.md#landing says why each copy is synced alone, never its filesystem.
fn sync_copy(copy: &Path) -> io::Result<usize> {
    let kind = std::fs::symlink_metadata(copy)?.file_type();
    if kind.is_symlink() {
        return Ok(0);
    }
    let mut synced = 0;
    if kind.is_dir() {
        for entry in std::fs::read_dir(copy)? {
            synced += sync_copy(&entry?.path())?;
        }
    }
    File::open(copy)?.sync_all()?;
    Ok(synced + 1)
}

/// the order a test sees a landing's durability steps in, on its own thread.
#[cfg(test)]
pub(crate) mod durable {
    use std::cell::RefCell;

    thread_local! {
        static STEPS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn note(step: &'static str) {
        STEPS.with(|steps| steps.borrow_mut().push(step));
    }

    pub(crate) fn take() -> Vec<&'static str> {
        STEPS.with(|steps| std::mem::take(&mut *steps.borrow_mut()))
    }
}

/// copies the tree at `from` to `to` by streaming its NAR into a restore of it, hashing the NAR
/// on the way, so the hash is of exactly the bytes the copy was made from.
fn copy_hashing(from: &Path, to: &Path) -> io::Result<shikumi_derivation::Sha256> {
    let (reader, writer) = io::pipe()?;
    shikumi_parallel::thread::beside(|scope| {
        let dumping = scope.start("dump", move || {
            let mut out = io::BufWriter::new(writer);
            shikumi_derivation::dump_into(from, &mut out)?;
            out.flush()
        })?;
        let restored = restore_hashing(reader, to);
        dumping.join().expect("a NAR's dump never panics")?;
        restored
    })
}

/// restores the NAR `nar` reads into `to`, hashing every byte it reads, what follows the NAR's
/// end included, so the hash is of exactly what was read. it's the one way a copy is made from a
/// NAR and held to its hash.
fn restore_hashing(nar: impl Read, to: &Path) -> io::Result<shikumi_derivation::Sha256> {
    let mut reading = HashingReader {
        inner: io::BufReader::with_capacity(1 << 20, nar),
        hashing: Hashing::new(io::sink()),
    };
    shikumi_derivation::restore(&mut reading, to)?;
    io::copy(&mut reading, &mut io::sink())?;
    Ok(reading.hashing.finish().0)
}

struct HashingReader<R> {
    inner: R,
    hashing: Hashing<io::Sink>,
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.hashing.write_all(&buffer[..read])?;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use shikumi_derivation::Sha256;

    use crate::Leasing;
    use crate::names::name;
    use crate::sweep::sweep;
    use crate::testing::planted::{consistent, fixture, land_one, row};
    use crate::testing::{path, record};

    // a batch lands each path as one landing would, in the order it was asked: a leased copy
    // stays, a changed one is forgotten, a path with no row is nothing, and the rest land, with
    // the one sync and the one record the batch makes.
    #[test]
    fn a_batch_lands_each_path_as_one_landing_would_in_order() {
        let (fixture, leased_row) = fixture();
        let other = |name: &str| {
            let front = fixture.front.parent().unwrap().join(name);
            std::fs::create_dir_all(&front).unwrap();
            std::fs::write(front.join("lib.rlib"), name).unwrap();
            (record(&fixture.database, &front, name), front)
        };
        let (landing, landing_front) = other("landing");
        let (changed, changed_front) = other("changed");
        shikumi_testing::after(
            &changed_front.join("lib.rlib"),
            fixture.front.parent().unwrap(),
        );
        std::fs::write(changed_front.join("lib.rlib"), "changes").unwrap();
        let reader = Leasing::new(fixture.cache.clone());
        reader
            .read(&fixture.database, std::slice::from_ref(&leased_row.path))
            .unwrap();
        let asked = [
            changed.path.clone(),
            path("none"),
            leased_row.path.clone(),
            landing.path.clone(),
        ];
        assert_eq!(
            land(&fixture.cache, &fixture.database, &asked)
                .unwrap()
                .each,
            [
                Landing::Changed,
                Landing::Nothing,
                Landing::Nothing,
                Landing::Landed {
                    synced: 2,
                    front: landing_front
                }
            ]
        );
        assert_eq!(row(&fixture, &changed.path), None);
        assert!(row(&fixture, &leased_row.path).unwrap().front.is_some());
        assert_eq!(row(&fixture, &landing.path).unwrap().front, None);
        consistent(&fixture);
    }

    // a landed tree is synced copy by copy, never by a sync of its whole filesystem: its root, its
    // nested directory and its two files are each synced before its name, its symlink by the
    // directory holding it, and the batch says no whole-filesystem sync ran. the count says the
    // landing reached each sync, not that the kernel wrote it.
    #[test]
    fn a_landed_tree_syncs_each_of_its_entries_and_not_its_filesystem() {
        let (fixture, _) = fixture();
        let front = fixture.front.parent().unwrap().join("tree");
        std::fs::create_dir_all(front.join("nested")).unwrap();
        std::fs::write(front.join("lib.rlib"), "!<arch>\n").unwrap();
        std::fs::write(front.join("nested").join("lib.rmeta"), "rust").unwrap();
        std::os::unix::fs::symlink("lib.rlib", front.join("link")).unwrap();
        let tree = record(&fixture.database, &front, "tree");
        let landed = land(
            &fixture.cache,
            &fixture.database,
            std::slice::from_ref(&tree.path),
        )
        .unwrap();
        assert_eq!(landed.whole_filesystem, None);
        assert_eq!(
            landed.each,
            [Landing::Landed {
                front: front.clone(),
                synced: 4,
            }]
        );
        consistent(&fixture);
    }

    // a landing makes the stable name the checked copy and records it there, and a copy the owner
    // releases afterwards is no longer what anything reads.
    #[test]
    fn a_landed_output_is_read_at_its_stable_name() {
        let (fixture, cached) = fixture();
        let landed = land_one(&fixture, &cached.path).unwrap();
        assert_eq!(
            landed,
            Landing::Landed {
                front: fixture.front.clone(),
                synced: 2,
            }
        );
        let row = row(&fixture, &cached.path).unwrap();
        assert_eq!(row.front, None);
        assert_eq!(
            std::fs::read(fixture.cache.named(&cached.path).join("lib.rlib")).unwrap(),
            b"!<arch>\n"
        );
        remove(&fixture.front).unwrap();
        consistent(&fixture);
    }

    // a copy changed in the front tier between two builds, after its stats were recorded, is
    // never landed or read: its row goes, and its unit runs again where a build wants it.
    #[test]
    fn a_copy_changed_between_two_builds_is_forgotten() {
        let (fixture, cached) = fixture();
        shikumi_testing::after(
            &fixture.front.join("lib.rlib"),
            fixture.front.parent().unwrap(),
        );
        std::fs::write(fixture.front.join("lib.rlib"), "changed\n").unwrap();
        assert_eq!(land_one(&fixture, &cached.path).unwrap(), Landing::Changed);
        assert_eq!(row(&fixture, &cached.path), None);
        assert!(!fixture.cache.named(&cached.path).exists());
    }

    // a copy whose bytes don't give the hash it's addressed with, as one changed while the owner
    // copied it reads, is refused rather than landed, with its row.
    #[test]
    fn a_copy_that_doesnt_give_its_hash_is_refused() {
        let (fixture, mut cached) = fixture();
        cached.nar_hash = Sha256::from_bytes([9; 32]);
        fixture
            .database
            .write({
                let cached = cached.clone();
                move |write| write.record_cached(std::slice::from_ref(&cached))
            })
            .unwrap();
        assert_eq!(land_one(&fixture, &cached.path).unwrap(), Landing::Changed);
        assert_eq!(row(&fixture, &cached.path), None);
        assert!(!fixture.cache.named(&cached.path).exists());
        assert_eq!(
            std::fs::read_dir(fixture.cache.landing()).unwrap().count(),
            0
        );
    }

    // a landing's rename into the stable names is made durable before its record: a power cut
    // can't be planted here, so this holds the order the guarantee rests on, the names
    // directory's sync after the renames and before the row says landed.
    #[test]
    fn a_landing_syncs_its_names_before_it_records_them() {
        let (fixture, cached) = fixture();
        durable::take();
        assert!(matches!(
            land_one(&fixture, &cached.path).unwrap(),
            Landing::Landed { .. }
        ));
        assert_eq!(
            durable::take(),
            vec!["names synced", "recorded"],
            "the record came before its rename was durable"
        );
    }

    // a crash at each step of a landing, followed by the sweep a later owner makes, leaves every
    // row with its bytes and every stable name a row's: the record is written only after the
    // rename, and what's renamed before it is only ever the checked copy.
    #[test]
    fn a_crash_at_each_step_of_a_landing_leaves_no_record_without_its_bytes() {
        for &stop in Stop::ALL {
            let (fixture, cached) = fixture();
            land_until(
                &fixture.cache,
                &fixture.database,
                std::slice::from_ref(&cached.path),
                Some(stop),
            )
            .unwrap();
            consistent(&fixture);
            sweep(&fixture.cache, &fixture.database).unwrap();
            consistent(&fixture);
            assert_eq!(
                std::fs::read_dir(fixture.cache.landing()).unwrap().count(),
                0,
                "{stop:?} left a temporary name after the sweep"
            );
            assert!(
                row(&fixture, &cached.path).is_some_and(|row| row.front.is_some()),
                "{stop:?}: a landing that never recorded itself changed the row"
            );
            // the next owner lands it whole.
            assert!(matches!(
                land_one(&fixture, &cached.path).unwrap(),
                Landing::Landed { .. }
            ));
            consistent(&fixture);
        }
    }

    // two builds that make one output each hand over a copy of it. whichever row is last, the
    // owner lands one copy at one stable name, and the name both builds made for it is that
    // name, so nothing is left with two copies or two names.
    #[test]
    fn two_builds_racing_on_one_output_leave_one_copy_and_one_name() {
        let (fixture, first) = fixture();
        let second_front = fixture.front.parent().unwrap().join("second-out");
        std::fs::create_dir_all(&second_front).unwrap();
        std::fs::write(second_front.join("lib.rlib"), "!<arch>\n").unwrap();
        let second = record(&fixture.database, &second_front, "out");
        let named = std::thread::scope(|scope| {
            let one = scope.spawn(|| name(&fixture.cache, &first).unwrap());
            let two = scope.spawn(|| name(&fixture.cache, &second).unwrap());
            (one.join().unwrap(), two.join().unwrap())
        });
        assert_eq!(named.0, named.1);
        let landed = land_one(&fixture, &first.path).unwrap();
        assert_eq!(
            landed,
            Landing::Landed {
                front: second_front.clone(),
                synced: 2,
            }
        );
        assert_eq!(land_one(&fixture, &first.path).unwrap(), Landing::Nothing);
        let names: Vec<_> = std::fs::read_dir(fixture.cache.names())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(first.path.base_name())]);
        assert!(
            !std::fs::symlink_metadata(&named.0)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        consistent(&fixture);
    }
}
