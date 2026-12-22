//! an output in the cache's front tier as a test plants one, and the cache's rows read back. this
//! crate's tests and the engine's share it.

use std::path::Path;

use shikumi_derivation::{Hashing, StorePath};
use shikumi_state::Database;

use crate::index::{CacheRead, CacheWrite};
use crate::{Cached, CopyStats};

pub fn path(name: &str) -> StorePath {
    StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}"))
        .expect("a test's name is a store path's")
}

/// records the copy at `front` as the output `name` a build handed over, with its stats and hash,
/// as a hand-over leaves it.
pub fn record(database: &Database, front: &Path, name: &str) -> Cached {
    let mut hashing = Hashing::new(std::io::sink());
    shikumi_derivation::dump_into(front, &mut hashing).expect("the test made the copy");
    let row = Cached {
        path: path(name),
        nar_hash: hashing.finish().0,
        bytes: 8,
        references: Vec::new(),
        stats: CopyStats::of(front).expect("the test made the copy"),
        front: Some(front.to_owned()),
    };
    database
        .write({
            let row = row.clone();
            move |write| write.record_cached(std::slice::from_ref(&row))
        })
        .expect("a test's database takes a row");
    row
}

/// `path`'s row, if it has one.
pub fn row(database: &Database, path: &StorePath) -> Option<Cached> {
    database
        .read(|read| read.cached(std::iter::once(path)))
        .expect("a test's database reads")
        .remove(path)
}

/// every row, by path.
pub fn rows(database: &Database) -> Vec<Cached> {
    let listed = |read: &shikumi_state::Read<'_>| {
        let names: Vec<String> = read
            .reading("list the cache", "SELECT path FROM cached ORDER BY path")?
            .query_map([], |row| row.get(0))
            .and_then(Iterator::collect)
            .map_err(read.fail("list the cache"))?;
        let paths: Vec<StorePath> = names
            .iter()
            .map(|name| StorePath::from_base_name(name).expect("a row names a store path"))
            .collect();
        let mut rows = read.cached(&paths)?;
        Ok(paths.iter().filter_map(|path| rows.remove(path)).collect())
    };
    database.read(listed).expect("a test's database reads")
}

/// a cache of a test's own with one output in its front tier, for this crate's tests.
#[cfg(test)]
pub(crate) mod planted {
    use std::path::PathBuf;

    use shikumi_derivation::StorePath;
    use shikumi_state::Database;

    use super::{record, rows};
    use crate::landing::{Landing, land};
    use crate::{Cache, CacheDir, CacheError, Cached};

    #[derive(Debug)]
    pub(crate) struct Fixture {
        _directory: tempfile::TempDir,
        pub(crate) cache: CacheDir,
        pub(crate) database: Database,
        pub(crate) front: PathBuf,
    }

    /// a cache with one output recorded at a front-tier copy, `out`, holding one file.
    pub(crate) fn fixture() -> (Fixture, Cached) {
        let directory = tempfile::tempdir().unwrap();
        let cache = CacheDir::new(directory.path().join("cache"));
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let front = directory.path().join("front").join("out");
        std::fs::create_dir_all(&front).unwrap();
        std::fs::write(front.join("lib.rlib"), "!<arch>\n").unwrap();
        let row = record(&database, &front, "out");
        (
            Fixture {
                _directory: directory,
                cache,
                database,
                front,
            },
            row,
        )
    }

    impl Fixture {
        /// the directory and the database as one, as the product passes them.
        pub(crate) fn both(&self) -> Cache {
            Cache::new(self.cache.clone(), self.database.clone())
        }
    }

    pub(crate) fn row(fixture: &Fixture, path: &StorePath) -> Option<Cached> {
        crate::testing::row(&fixture.database, path)
    }

    /// every row's copy is where it says, whole, and every stable name is a row's.
    pub(crate) fn consistent(fixture: &Fixture) {
        let rows = rows(&fixture.database);
        for row in &rows {
            let copy = row.copy(&fixture.cache);
            assert!(
                row.stats.hold(&copy),
                "{} is recorded at {}, which doesn't hold it",
                row.path,
                copy.display()
            );
        }
        if let Ok(entries) = std::fs::read_dir(fixture.cache.names()) {
            for entry in entries {
                let name = entry.unwrap().file_name();
                assert!(
                    rows.iter()
                        .any(|row| row.path.base_name() == name.to_string_lossy()),
                    "{name:?} is a stable name no row names"
                );
            }
        }
    }

    pub(crate) fn land_one(fixture: &Fixture, path: &StorePath) -> Result<Landing, CacheError> {
        land(&fixture.both(), std::slice::from_ref(path)).map(|mut landed| landed.remove(0))
    }
}
