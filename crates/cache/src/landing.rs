//! the owner's landing of front-tier copies in the disk tier, and the directory each writer makes a
//! copy, a link or a lease in before its rename. docs/architecture/cache.md#landing says the order
//! a landing goes in and what a crash leaves.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use shikumi_derivation::{Hashing, StorePath};
use shikumi_parallel::rayon::prelude::*;
use shikumi_state::lock;

use crate::index::{CacheRead, CacheWrite, hash_in_place};
use crate::lease::{leased, releasing};
use crate::names::{put_named, sync_names};
use crate::{Cache, CacheDir, CacheError, Cached, CopyStats, Downloads};
use shikumi_tree::remove_tree;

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
        let _ = remove_tree(&self.dir);
    }
}

/// what landing one path came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Landing {
    /// its copy went from the front tier to its stable name, recorded, and left nothing behind.
    Moved,
    /// its copy at its stable name, recorded, was made from `front`, on another filesystem. no
    /// lease names `front` and no build finds it there any more, so the caller removes it, a
    /// download once no build holds it.
    Copied { front: PathBuf },
    /// it had landed already, a later build's copy replaced the one asked for, or a live build
    /// leases it or holds its download, so it stays in the front tier for a later landing.
    Nothing,
    /// its front-tier copy doesn't hold its recorded stats or the hash it's addressed with, so
    /// it's forgotten, and its unit runs again where a build wants it.
    Changed,
    /// the disk tier's filesystem, at the cache's root, has no room for it. it stays in the front
    /// tier.
    Full(PathBuf),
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
/// docs/architecture/cache.md says. a copy it moves out of one of `downloads` comes off that one's
/// count.
pub(crate) fn land(
    cache: &Cache,
    downloads: &[Downloads],
    paths: &[StorePath],
) -> Result<Vec<Landing>, CacheError> {
    land_until(cache, downloads, paths, None)
}

/// a checked copy of a path, synced, on the disk tier's filesystem.
enum Ready {
    /// the front tier's own, or one already at its stable name, where a landing died between its
    /// rename and its record.
    There(PathBuf),
    /// one this landing made, under a temporary name.
    Made(PathBuf),
}

impl Ready {
    fn at(&self) -> &Path {
        match self {
            Self::There(at) | Self::Made(at) => at,
        }
    }
}

/// what checking one path's front-tier copy came to.
enum Checked {
    Ready(Ready),
    Changed,
    Full,
}

fn land_until(
    Cache {
        dir: cache,
        database,
    }: &Cache,
    downloads: &[Downloads],
    paths: &[StorePath],
    #[cfg(test)] stop: Option<Stop>,
    #[cfg(not(test))] _stop: Option<()>,
) -> Result<Vec<Landing>, CacheError> {
    let mut landings = vec![Landing::Nothing; paths.len()];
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
            (!leased.holds(path.base_name())).then_some((at, row, front))
        })
        .collect();
    let temporary = Writing::new(cache).map_err(CacheError::io(&cache.landing()))?;
    let device = |at: &Path| std::fs::symlink_metadata(at).map(|meta| meta.dev());
    let here = device(&cache.landing()).map_err(CacheError::io(&cache.landing()))?;
    let checked = landing
        .par_iter()
        .map(|(_, row, front)| {
            // its stable name already, where a landing died between its rename and its record.
            let at = row.copy(cache);
            let moved = at != **front;
            if !moved && !row.stats.hold(front) {
                return Ok(Checked::Changed);
            }
            // one already on this filesystem is moved, so it's checked and synced where it is.
            if moved || device(front).is_ok_and(|on| on == here) {
                return match hash_in_place(&at) {
                    Ok(hash) if hash == row.nar_hash => {
                        sync_copy(&at).map_err(CacheError::io(&at))?;
                        Ok(Checked::Ready(Ready::There(at)))
                    }
                    Ok(_) => Ok(Checked::Changed),
                    Err(error) => Err(CacheError::io(&at)(error)),
                };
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
                Ok(Some(())) => Ok(Checked::Ready(Ready::Made(copy))),
                Ok(None) => remove_tree(&copy)
                    .map(|()| Checked::Changed)
                    .map_err(CacheError::io(&copy)),
                Err(error) => {
                    let _ = remove_tree(&copy);
                    if error.raw_os_error() == Some(libc::ENOSPC) {
                        return Ok(Checked::Full);
                    }
                    Err(CacheError::io(front)(error))
                }
            }
        })
        .collect::<Vec<Result<Checked, CacheError>>>();
    let mut changed = Vec::new();
    let mut ready = Vec::new();
    let mut failed = None;
    for ((at, row, front), checked) in landing.into_iter().zip(checked) {
        match checked {
            Ok(Checked::Ready(copy)) => ready.push((at, row, front, copy)),
            Ok(Checked::Changed) => {
                changed.push(row.path.clone());
                landings[at] = Landing::Changed;
            }
            Ok(Checked::Full) => landings[at] = Landing::Full(cache.root().to_owned()),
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
    if ready.is_empty() {
        return Ok(landings);
    }
    #[cfg(test)]
    if stop == Some(Stop::Copied) {
        return Ok(landings);
    }
    let landed: Vec<(usize, Landing)> = releasing(cache, |leased| {
        let mut put = Vec::with_capacity(ready.len());
        for (at, row, front, copy) in &ready {
            if leased.holds(row.path.base_name()) {
                // one made for this landing goes. the front tier's own stays where it is.
                if let Ready::Made(copy) = copy {
                    remove_tree(copy).map_err(CacheError::io(copy))?;
                }
                continue;
            }
            let named = cache.named(&row.path);
            if copy.at() != named {
                let name = || put_named(copy.at(), &named);
                let put = match Downloads::holding(downloads, copy.at()) {
                    Some(downloads) => downloads.give(copy.at(), name),
                    None => name().map(|()| true),
                };
                if !put.map_err(CacheError::io(&named))? {
                    continue;
                }
            }
            let landing = match copy {
                Ready::There(_) => Landing::Moved,
                Ready::Made(_) => Landing::Copied {
                    front: front.to_path_buf(),
                },
            };
            put.push((*at, *row, *front, named, landing));
        }
        #[cfg(test)]
        if stop == Some(Stop::Renamed) {
            return Ok(Vec::new());
        }
        if !put.is_empty() {
            sync_names(cache).map_err(CacheError::io(&cache.names()))?;
        }
        let recording: Vec<(StorePath, PathBuf, CopyStats)> = put
            .par_iter()
            .map(|(_, row, front, named, _)| {
                let stats = CopyStats::of(named).map_err(CacheError::io(named))?;
                Ok((row.path.clone(), front.to_path_buf(), stats))
            })
            .collect::<Result<_, CacheError>>()?;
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
            .map(|((at, .., landing), _)| (at, landing))
            .collect())
    })?;
    for (at, landing) in landed {
        landings[at] = landing;
    }
    Ok(landings)
}

/// syncs every file and directory of the copy at `copy`, deepest first. a symlink has nothing of
/// its own to sync, so the directory holding it is synced. docs/architecture/cache.md#landing says
/// why each copy is synced alone, never its filesystem.
fn sync_copy(copy: &Path) -> io::Result<()> {
    let kind = std::fs::symlink_metadata(copy)?.file_type();
    if kind.is_symlink() {
        return Ok(());
    }
    if kind.is_dir() {
        for entry in std::fs::read_dir(copy)? {
            sync_copy(&entry?.path())?;
        }
    }
    File::open(copy)?.sync_all()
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
        let (landing, _) = other("landing");
        let (changed, changed_front) = other("changed");
        shikumi_testing::after(
            &changed_front.join("lib.rlib"),
            fixture.front.parent().unwrap(),
        );
        std::fs::write(changed_front.join("lib.rlib"), "changes").unwrap();
        let reader = Leasing::new(fixture.both());
        reader.read(std::slice::from_ref(&leased_row.path)).unwrap();
        let asked = [
            changed.path.clone(),
            path("none"),
            leased_row.path.clone(),
            landing.path.clone(),
        ];
        assert_eq!(
            land(&fixture.both(), &[], &asked).unwrap(),
            [
                Landing::Changed,
                Landing::Nothing,
                Landing::Nothing,
                Landing::Moved
            ]
        );
        assert_eq!(row(&fixture, &changed.path), None);
        assert!(row(&fixture, &leased_row.path).unwrap().front.is_some());
        assert_eq!(row(&fixture, &landing.path).unwrap().front, None);
        consistent(&fixture);
    }

    // a landed tree is synced entry by entry, never by a sync of its whole filesystem, which would
    // wait on every other program's writes. that's its root, its nested directory and its two
    // files. its symlink goes with the directory holding it.
    #[test]
    fn a_tree_s_sync_is_of_each_of_its_entries_and_not_its_filesystem() {
        use shikumi_sandbox::count::{Operation, count};
        let directory = tempfile::tempdir().unwrap();
        let tree = directory.path().join("tree");
        std::fs::create_dir_all(tree.join("nested")).unwrap();
        std::fs::write(tree.join("lib.rlib"), "!<arch>\n").unwrap();
        std::fs::write(tree.join("nested").join("lib.rmeta"), "rust").unwrap();
        std::os::unix::fs::symlink("lib.rlib", tree.join("link")).unwrap();
        let ((), counts) = count(|| sync_copy(&tree).unwrap()).unwrap();
        assert_eq!(counts.get(Operation::Fsync), 4);
    }

    #[test]
    fn a_copy_already_on_the_disk_tier_s_filesystem_lands_by_a_rename() {
        let (fixture, cached) = fixture();
        let file = |at: &Path| std::fs::metadata(at.join("lib.rlib")).unwrap().ino();
        let handed = file(&fixture.front);
        assert_eq!(land_one(&fixture, &cached.path).unwrap(), Landing::Moved);
        assert_eq!(
            file(&fixture.cache.named(&cached.path)),
            handed,
            "it was copied"
        );
        assert!(!fixture.front.exists());
    }

    // a landing that died once the copy had moved, before its row said so, is finished by the next.
    #[test]
    fn a_landing_cut_short_after_its_rename_is_finished_by_the_next() {
        let (fixture, cached) = fixture();
        land_until(
            &fixture.both(),
            &[],
            std::slice::from_ref(&cached.path),
            Some(Stop::Renamed),
        )
        .unwrap();
        assert!(!fixture.front.exists());
        assert_eq!(land_one(&fixture, &cached.path).unwrap(), Landing::Moved);
        assert_eq!(row(&fixture, &cached.path).unwrap().front, None);
    }

    // a landing that died there left the only bytes at the stable name. an owner whose own landing
    // fails still sweeps, and that sweep spares them.
    #[test]
    fn the_sweep_spares_the_copy_a_dead_landing_moved() {
        let (fixture, cached) = fixture();
        land_until(
            &fixture.both(),
            &[],
            std::slice::from_ref(&cached.path),
            Some(Stop::Renamed),
        )
        .unwrap();
        sweep(&fixture.both()).unwrap();
        assert_eq!(
            std::fs::read(fixture.cache.named(&cached.path).join("lib.rlib")).unwrap(),
            b"!<arch>\n",
        );
    }

    #[test]
    fn a_landed_output_is_read_at_its_stable_name() {
        let (fixture, cached) = fixture();
        let landed = land_one(&fixture, &cached.path).unwrap();
        assert_eq!(landed, Landing::Moved);
        let row = row(&fixture, &cached.path).unwrap();
        assert_eq!(row.front, None);
        assert_eq!(
            std::fs::read(fixture.cache.named(&cached.path).join("lib.rlib")).unwrap(),
            b"!<arch>\n"
        );
        remove_tree(&fixture.front).unwrap();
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
        assert_eq!(land_one(&fixture, &cached.path).unwrap(), Landing::Moved);
        assert_eq!(
            durable::take(),
            vec!["names synced", "recorded"],
            "the record came before its rename was durable"
        );
    }

    // a crash at each step of a landing, followed by the sweep a later owner makes, leaves every
    // row with its bytes and every stable name a row's.
    #[test]
    fn a_crash_at_each_step_of_a_landing_leaves_no_record_without_its_bytes() {
        for &stop in Stop::ALL {
            let (fixture, cached) = fixture();
            land_until(
                &fixture.both(),
                &[],
                std::slice::from_ref(&cached.path),
                Some(stop),
            )
            .unwrap();
            consistent(&fixture);
            sweep(&fixture.both()).unwrap();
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
            assert_eq!(land_one(&fixture, &cached.path).unwrap(), Landing::Moved);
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
        assert_eq!(landed, Landing::Moved);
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
