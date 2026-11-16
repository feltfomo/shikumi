//! the warm manifest's last-used times: one row per output a command recently hit, shared by every
//! worktree, so an output one worktree used stays rooted for another until it goes unused for long
//! enough. Shikumi keeps these because Nix's collector has no notion of recent use. expiring is a
//! range delete on the time index; what each operation costs is in
//! docs/explanation/architecture.md, under Scale.

use shikumi_derivation::StorePath;

use crate::StateError;
use crate::database::{Read, Write};

impl Write<'_> {
    /// marks each output as used at `now_ms`, in milliseconds since the Unix epoch. a time
    /// earlier than the one recorded keeps the later, since commands' clocks can disagree.
    pub fn touch_warm(&self, paths: &[StorePath], now_ms: i64) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::TouchWarm, || {
            let mut statement = self
                .connection
                .prepare_cached(
                    "INSERT INTO warm (path, last_used_ms) VALUES (?1, ?2)
                     ON CONFLICT (path) DO UPDATE SET
                         last_used_ms = max(last_used_ms, excluded.last_used_ms)",
                )
                .map_err(self.fail("prepare a warm hit"))?;
            for path in paths {
                statement
                    .execute(rusqlite::params![path.base_name(), now_ms])
                    .map_err(self.fail("record a warm hit"))?;
            }
            Ok(())
        })
    }

    /// drops every output last used before `cutoff_ms` and returns how many went.
    pub fn expire_warm(&self, cutoff_ms: i64) -> Result<usize, StateError> {
        self.writing(crate::durability::Kind::ExpireWarm, || {
            self.connection
                .prepare_cached("DELETE FROM warm WHERE last_used_ms < ?1")
                .and_then(|mut statement| statement.execute([cutoff_ms]))
                .map_err(self.fail("expire warm outputs"))
        })
    }

    /// drops these outputs whatever their time, such as ones the store no longer holds.
    pub fn forget_warm(&self, paths: &[StorePath]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::ForgetWarm, || {
            let mut statement = self
                .connection
                .prepare_cached("DELETE FROM warm WHERE path = ?1")
                .map_err(self.fail("prepare a warm removal"))?;
            for path in paths {
                statement
                    .execute([path.base_name()])
                    .map_err(self.fail("forget a warm output"))?;
            }
            Ok(())
        })
    }
}

impl Read<'_> {
    /// every output in the warm manifest, in path order.
    pub fn warm_paths(&self) -> Result<Vec<StorePath>, StateError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT path FROM warm ORDER BY path")
            .map_err(self.fail("prepare a warm listing"))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(self.fail("list warm outputs"))?;
        rows.map(|row| self.warm_path(row.map_err(self.fail("read a warm output"))?))
            .collect()
    }

    /// every output in the warm manifest, in path order, with its last-used time.
    pub fn warm(&self) -> Result<Vec<(StorePath, i64)>, StateError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT path, last_used_ms FROM warm ORDER BY path")
            .map_err(self.fail("prepare a warm listing"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(self.fail("list warm outputs"))?;
        rows.map(|row| {
            let (path, last_used) = row.map_err(self.fail("read a warm output"))?;
            Ok((self.warm_path(path)?, last_used))
        })
        .collect()
    }

    fn warm_path(&self, path: String) -> Result<StorePath, StateError> {
        StorePath::from_base_name(&path).map_err(|error| StateError::Row {
            path: self.path.to_owned(),
            detail: format!("the warm output '{path}' isn't a store path: {error}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::Database;

    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    #[test]
    fn a_hit_refreshes_and_an_old_entry_expires() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let (a, b, c) = (path("a"), path("b"), path("c"));
        let all = [a.clone(), b.clone(), c.clone()];
        database
            .write(move |write| write.touch_warm(&all, 100))
            .unwrap();
        // a is hit again later, and a hit from a clock behind keeps b's later time.
        database
            .write({
                let (a, b) = (a.clone(), b.clone());
                move |write| {
                    write.touch_warm(std::slice::from_ref(&a), 300)?;
                    write.touch_warm(std::slice::from_ref(&b), 50)
                }
            })
            .unwrap();
        let expired = database.write(|write| write.expire_warm(200)).unwrap();
        assert_eq!(expired, 2);
        assert_eq!(
            database.read(|read| read.warm()).unwrap(),
            vec![(a.clone(), 300)]
        );
        assert_eq!(
            database.read(|read| read.warm_paths()).unwrap(),
            vec![a.clone()]
        );

        let forgotten = a.clone();
        database
            .write(move |write| write.forget_warm(std::slice::from_ref(&forgotten)))
            .unwrap();
        assert!(database.read(|read| read.warm()).unwrap().is_empty());
    }
}
