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
