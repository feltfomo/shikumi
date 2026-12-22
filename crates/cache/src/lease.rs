//! the leases readers and hand-overs hold on the cache's copies, and the lock that keeps a release
//! from passing one. docs/architecture/cache.md#leases says how the two fit together.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use shikumi_derivation::StorePath;
use shikumi_state::Database;

use crate::index::CacheRead;
use crate::landing::Writing;
use crate::{CacheDir, CacheError, Cached};

/// a lease on the cache's copies, held from before its holder reads where they are until it's
/// done with them. it's one file, named for no path, that lists the paths, so a build leasing
/// thousands holds one descriptor. the file is locked before it's renamed into the leases
/// directory, so the owner finds only whole lists, each locked while its holder lives.
#[derive(Debug)]
pub struct Lease {
    held: File,
    at: PathBuf,
}

impl Lease {
    fn new(cache: &CacheDir, lines: impl IntoIterator<Item = String>) -> io::Result<Self> {
        let name = shikumi_state::unique_name("");
        let temporary = Writing::new(cache)?;
        let writing = temporary.join("lease");
        let mut held = File::create_new(&writing)?;
        held.lock()?;
        held.write_all(listed(lines).as_bytes())?;
        let at = cache.leases().join(name);
        std::fs::rename(&writing, &at)?;
        Ok(Self { held, at })
    }

    /// adds `lines` to the list, in one write. the caller holds the leases directory's shared
    /// lock, which a release takes whole, so no release reads the list halfway through it.
    fn add(&mut self, lines: impl IntoIterator<Item = String>) -> io::Result<()> {
        self.held.write_all(listed(lines).as_bytes())
    }
}

fn listed(lines: impl IntoIterator<Item = String>) -> String {
    let mut listed = String::new();
    for line in lines {
        listed.push_str(&line);
        listed.push('\n');
    }
    listed
}

impl Drop for Lease {
    fn drop(&mut self) {
        // a lease left behind by a holder that couldn't remove it holds nothing once its lock is
        // gone, and the sweep removes it then.
        let _ = std::fs::remove_file(&self.at);
    }
}

/// leases the build directories `dirs` in the front tier while their build hands them over, so
/// the sweep leaves each until the rows naming its copies are in. a directory's line is its whole
/// path, which no path's base name can be.
pub fn lease_dirs(cache: &CacheDir, dirs: &[PathBuf]) -> io::Result<Lease> {
    cache.make()?;
    Lease::new(
        cache,
        dirs.iter().map(|dir| dir.to_string_lossy().into_owned()),
    )
}

/// the line of a lease that means every copy in the cache. no path's base name is this, and no
/// directory's whole path.
const EVERYTHING: &str = "*";

/// what the live leases name.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Leased(HashSet<String>);

impl Leased {
    /// whether a live lease holds `name`, a path's base name or a build directory's whole path.
    /// what lets anything go asks this, so nothing goes while a lease means everything.
    pub(crate) fn holds(&self, name: &str) -> bool {
        self.0.contains(EVERYTHING) || self.0.contains(name)
    }
}

/// what every live lease names. a lease whose lock is free was left by a holder that's gone, and is
/// removed.
pub(crate) fn leased(cache: &CacheDir) -> io::Result<Leased> {
    let mut leased = Leased::default();
    let entries = match std::fs::read_dir(cache.leases()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(leased),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let at = entry?.path();
        let Ok(mut file) = File::open(&at) else {
            continue;
        };
        match file.try_lock_shared() {
            Ok(()) => {
                std::fs::remove_file(&at)?;
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let mut listed = String::new();
                file.read_to_string(&mut listed)?;
                leased.0.extend(listed.lines().map(str::to_owned));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(leased)
}

/// one reader of the cache, such as a build, with its one lease, which grows as the reader finds
/// more: every copy a row it read names stays where the row says for as long as this lives, or
/// until [`Leasing::release`].
#[derive(Debug)]
pub struct Leasing {
    cache: CacheDir,
    held: std::sync::Mutex<Holding>,
}

/// what a reader's lease covers.
#[derive(Debug)]
enum Holding {
    Nothing,
    /// each path it found a row of.
    Listed(Lease),
    Everything {
        _lease: Lease,
    },
}

impl Leasing {
    pub fn new(cache: CacheDir) -> Self {
        Self {
            cache,
            held: std::sync::Mutex::new(Holding::Nothing),
        }
    }

    pub fn cache(&self) -> &CacheDir {
        &self.cache
    }

    /// the rows of whichever of `paths` the cache is home to, each added to the lease, both under
    /// the leases directory's shared lock. docs/architecture/cache.md#leases says why.
    pub fn read(
        &self,
        database: &Database,
        paths: &[StorePath],
    ) -> Result<HashMap<StorePath, Cached>, CacheError> {
        let _shared = self
            .shared()
            .map_err(CacheError::io(&self.cache.leases()))?;
        let rows = database.read(|read| read.cached(paths))?;
        self.add(rows.keys())
            .map_err(CacheError::io(&self.cache.leases()))?;
        Ok(rows)
    }

    /// where each of `paths` is on disk to read, in their order: the cache's copy, under this
    /// lease, where the cache is its home, and otherwise its place in the store `store`.
    pub fn located(
        &self,
        database: &Database,
        store: &shikumi_derivation::StoreDir,
        paths: &[StorePath],
    ) -> Result<Vec<PathBuf>, CacheError> {
        let rows = self.read(database, paths)?;
        Ok(paths
            .iter()
            .map(|path| {
                rows.get(path).map_or_else(
                    || PathBuf::from(store.display(path)),
                    |row| row.copy(&self.cache),
                )
            })
            .collect())
    }

    /// each of `paths`' home, its record and its row read together, with every row it found added
    /// to the lease under the same shared lock [`Leasing::read`] takes.
    pub fn homes(
        &self,
        database: &Database,
        paths: &[StorePath],
    ) -> Result<HashMap<StorePath, crate::Homed>, CacheError> {
        let _shared = self
            .shared()
            .map_err(CacheError::io(&self.cache.leases()))?;
        let homes = database.read(|read| read.homes(paths))?;
        self.add(homes.values().filter_map(|home| match home {
            crate::Homed::Cache(Some(row)) => Some(&row.path),
            _ => None,
        }))
        .map_err(CacheError::io(&self.cache.leases()))?;
        Ok(homes)
    }

    /// has the lease cover every copy in the cache, until it's released. a build asks this before
    /// its first unit starts, so no lookup writes beside its compilers. it's under the leases
    /// directory's shared lock, so a release that began before it has finished, and one that begins
    /// after finds it.
    pub fn cover_everything(&self) -> io::Result<()> {
        let _shared = self.shared()?;
        let mut held = self.holding();
        let everything = std::iter::once(EVERYTHING.to_owned());
        *held = match std::mem::replace(&mut *held, Holding::Nothing) {
            Holding::Nothing => Holding::Everything {
                _lease: Lease::new(&self.cache, everything)?,
            },
            Holding::Listed(mut lease) => {
                lease.add(everything)?;
                Holding::Everything { _lease: lease }
            }
            covered @ Holding::Everything { .. } => covered,
        };
        Ok(())
    }

    fn holding(&self) -> std::sync::MutexGuard<'_, Holding> {
        self.held.lock().expect("no panic holds a lease")
    }

    /// the leases directory's shared lock, held as long as what it returns lives.
    fn shared(&self) -> io::Result<File> {
        self.cache.make()?;
        let leases = File::open(self.cache.leases())?;
        leases.lock_shared()?;
        Ok(leases)
    }

    /// adds `paths` to the lease, made now if this reader has none yet and there's one to add. a
    /// lease that covers everything has them already.
    fn add<'a>(&self, paths: impl IntoIterator<Item = &'a StorePath>) -> io::Result<()> {
        let mut lines = paths
            .into_iter()
            .map(|path| path.base_name().to_owned())
            .peekable();
        if lines.peek().is_none() {
            return Ok(());
        }
        let mut held = self.holding();
        match &mut *held {
            Holding::Everything { .. } => Ok(()),
            Holding::Listed(lease) => lease.add(lines),
            Holding::Nothing => {
                Lease::new(&self.cache, lines).map(|new| *held = Holding::Listed(new))
            }
        }
    }

    /// lets every copy this read go, once nothing reads them.
    pub fn release(&self) {
        *self.holding() = Holding::Nothing;
    }
}

/// runs `release` with the leases directory's lock held whole, given what every live lease names,
/// so no build leases a path and reads its row while a copy of it is let go.
pub(crate) fn releasing<R>(
    cache: &CacheDir,
    release: impl FnOnce(&Leased) -> Result<R, CacheError>,
) -> Result<R, CacheError> {
    cache.make().map_err(CacheError::io(&cache.leases()))?;
    let leases = File::open(cache.leases()).map_err(CacheError::io(&cache.leases()))?;
    leases.lock().map_err(CacheError::io(&cache.leases()))?;
    release(&leased(cache).map_err(CacheError::io(&cache.leases()))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::landing::Landing;
    use crate::testing::planted::{consistent, fixture, land_one, row};
    use crate::testing::{path, record};

    // a copy a live reading leased stays where its row says, and the row with it, until the
    // reading is gone. then it lands.
    #[test]
    fn a_leased_copy_isnt_landed_from_under_its_reader() {
        let (fixture, cached) = fixture();
        let reading = Leasing::new(fixture.cache.clone());
        let rows = reading
            .read(&fixture.database, std::slice::from_ref(&cached.path))
            .unwrap();
        assert_eq!(rows[&cached.path].front, Some(fixture.front.clone()));
        assert_eq!(land_one(&fixture, &cached.path).unwrap(), Landing::Nothing);
        assert_eq!(
            row(&fixture, &cached.path).unwrap().front,
            Some(fixture.front.clone())
        );
        assert!(cached.stats.hold(&fixture.front));
        drop(reading);
        assert_eq!(
            land_one(&fixture, &cached.path).unwrap(),
            Landing::Landed {
                front: fixture.front.clone(),
                synced: 2,
            }
        );
        consistent(&fixture);
    }

    // a reader leases only what it found a row of, in one file however often it reads, which
    // names every row it read while it lives. a lease whose holder is gone is removed rather than
    // kept.
    #[test]
    fn a_reader_s_one_lease_names_every_row_it_read_while_it_lives() {
        let (fixture, cached) = fixture();
        let other = record(&fixture.database, &fixture.front, "other");
        let reader = Leasing::new(fixture.cache.clone());
        let files = || std::fs::read_dir(fixture.cache.leases()).unwrap().count();
        reader.read(&fixture.database, &[path("none")]).unwrap();
        assert_eq!(files(), 0, "a read that found no row leased");
        reader
            .read(&fixture.database, std::slice::from_ref(&cached.path))
            .unwrap();
        reader
            .read(&fixture.database, &[other.path.clone(), path("none")])
            .unwrap();
        assert_eq!(files(), 1);
        let leased_now = leased(&fixture.cache).unwrap();
        assert_eq!(
            leased_now,
            Leased(HashSet::from([
                cached.path.base_name().to_owned(),
                other.path.base_name().to_owned()
            ]))
        );
        drop(reader);
        assert_eq!(leased(&fixture.cache).unwrap(), Leased::default());
    }

    // once its lease covers everything, a reader's lookup writes nothing, whatever it finds, and no
    // copy goes, one it never read included.
    #[test]
    fn a_lease_on_everything_is_never_written_again_and_holds_every_copy() {
        let (fixture, cached) = fixture();
        let reader = Leasing::new(fixture.cache.clone());
        reader.cover_everything().unwrap();
        let written = || {
            let mut leases: Vec<_> = std::fs::read_dir(fixture.cache.leases())
                .unwrap()
                .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
                .collect();
            leases.sort();
            leases
        };
        assert_eq!(written(), ["*\n"]);
        assert_eq!(land_one(&fixture, &cached.path).unwrap(), Landing::Nothing);
        reader
            .read(&fixture.database, std::slice::from_ref(&cached.path))
            .unwrap();
        assert_eq!(written(), ["*\n"], "a lookup wrote to the lease");
        reader.release();
        assert!(matches!(
            land_one(&fixture, &cached.path).unwrap(),
            Landing::Landed { .. }
        ));
    }

    // both orders of a release and the line that covers everything. a release already under way
    // finishes before the line is in, and one that begins after finds it. the release here holds on
    // until the reader is seen waiting for it, so neither order is left to timing.
    #[test]
    fn a_release_ends_before_the_line_or_finds_it() {
        let (fixture, _) = fixture();
        fixture.cache.make().unwrap();
        let reader = Leasing::new(fixture.cache.clone());
        let inode = std::os::unix::fs::MetadataExt::ino(
            &std::fs::metadata(fixture.cache.leases()).unwrap(),
        );
        std::thread::scope(|scope| {
            let covering = releasing(&fixture.cache, |leased| {
                assert!(
                    !leased.holds("anything"),
                    "the line was in before the release"
                );
                let covering = scope.spawn(|| reader.cover_everything());
                assert!(
                    shikumi_testing::within(std::time::Duration::from_secs(30), || {
                        shikumi_testing::lock_waited_on(inode)
                    }),
                    "the reader didn't wait for the release under way"
                );
                assert!(!covering.is_finished());
                Ok(covering)
            })
            .unwrap();
            covering.join().unwrap().unwrap();
        });
        releasing(&fixture.cache, |leased| {
            assert!(leased.holds("anything"), "a later release missed the line");
            Ok(())
        })
        .unwrap();
    }

    // a build that was killed leaves its line behind with nothing holding its lock. it holds
    // nothing then, or no copy would ever go again.
    #[test]
    fn a_killed_build_s_line_on_everything_holds_nothing() {
        let (fixture, cached) = fixture();
        fixture.cache.make().unwrap();
        std::fs::write(fixture.cache.leases().join("dead"), "*\n").unwrap();
        assert!(matches!(
            land_one(&fixture, &cached.path).unwrap(),
            Landing::Landed { .. }
        ));
    }
}
