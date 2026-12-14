//! Shikumi's own cache of what the owned sandbox made: where it lives on disk and its index in the
//! database. the index is the user's, so a second worktree finds what the first made. how the
//! two tiers, the owner, leases and eviction fit together is in
//! docs/architecture/cache.md.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use shikumi_derivation::{Sha256, StorePath};

use crate::StateError;
use crate::database::{Read, Write};

/// in the cache home, the directory of this cache, versioned by its layout.
const LAYOUT: &str = "outputs-v1";
/// in the cache's directory, each path's stable name, the disk tier's copy once landed.
const NAMED: &str = "named";
/// in the cache's directory, each live build's lease, which names the paths whose front-tier
/// copies it may read.
const LEASES: &str = "leases";
/// in the cache's directory, each path's lock, which whoever lands it or makes its name holds.
const LOCKS: &str = "locks";
/// in the cache's directory, where a copy is made before it's renamed to its stable name.
const LANDING: &str = "landing";
/// in the cache's directory, the lock a writer shares while it makes its own directory in
/// [`LANDING`], and the sweep takes whole.
const LANDING_LOCK: &str = "landing.lock";

/// the user's cache home, which every cache of Shikumi's lives under: `XDG_CACHE_HOME`, or
/// `.cache` in `HOME`. none where neither gives one.
pub fn cache_home() -> Option<PathBuf> {
    cache_home_from(std::env::var_os("XDG_CACHE_HOME"), std::env::var_os("HOME"))
}

/// a relative `XDG_CACHE_HOME` is ignored, as [`crate::StateDir`] ignores a relative state home.
fn cache_home_from(
    cache_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    match cache_home
        .map(PathBuf::from)
        .filter(|base| base.is_absolute())
    {
        Some(base) => Some(base),
        None => home
            .filter(|v| !v.is_empty())
            .map(|home| PathBuf::from(home).join(".cache")),
    }
}

/// the user's cache directory for unit outputs: `$XDG_CACHE_HOME/shikumi/outputs-v1`, or
/// `~/.cache/shikumi/outputs-v1` when that's unset, beside the context cache.
#[derive(Debug, Clone)]
pub struct CacheDir {
    root: PathBuf,
    /// whether [`CacheDir::make`] made its directories, shared by every clone, since a build names
    /// and leases thousands of paths through one.
    made: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl PartialEq for CacheDir {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
    }
}

impl Eq for CacheDir {}

impl CacheDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            made: std::sync::Arc::default(),
        }
    }

    /// the directory for this user, under [`cache_home`].
    pub fn for_user() -> Result<Self, StateError> {
        let base = cache_home().ok_or(StateError::NoStateDirectory)?;
        Ok(Self::new(base.join("shikumi").join(LAYOUT)))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `path`'s stable name, which everything outside a build that names the output names.
    pub fn named(&self, path: &StorePath) -> PathBuf {
        self.root.join(NAMED).join(path.base_name())
    }

    /// the directory of stable names.
    pub fn names(&self) -> PathBuf {
        self.root.join(NAMED)
    }

    /// the directory of builds' leases, each a list of the paths whose copies its build may bind.
    pub fn leases(&self) -> PathBuf {
        self.root.join(LEASES)
    }

    /// `path`'s lock, held by whoever lands it or makes its stable name.
    pub fn lock(&self, path: &StorePath) -> PathBuf {
        self.root.join(LOCKS).join(path.base_name())
    }

    /// where copies are made before their rename to a stable name, each writer's in a directory
    /// of its own.
    pub fn landing(&self) -> PathBuf {
        self.root.join(LANDING)
    }

    /// the lock a writer shares while it makes and locks its directory in [`Self::landing`], and
    /// the sweep takes whole, so the sweep never finds a writer's directory not yet locked.
    pub fn landing_lock(&self) -> PathBuf {
        self.root.join(LANDING_LOCK)
    }

    /// makes the cache's directories, once a writer needs them, and only the first time.
    pub fn make(&self) -> std::io::Result<()> {
        use std::sync::atomic::Ordering;
        if self.made.load(Ordering::Acquire) {
            return Ok(());
        }
        for dir in [NAMED, LEASES, LOCKS, LANDING] {
            std::fs::create_dir_all(self.root.join(dir))?;
        }
        self.made.store(true, Ordering::Release);
        Ok(())
    }
}

/// the stats of every file, link and directory in a copy, a file alone included, each by its path
/// inside it. a copy that still stats as these has had nothing written to it since, since any
/// write moves a file's ctime. only [`CopyStats::of`] makes one, from a copy on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyStats(String);

impl CopyStats {
    /// the stats of the copy at `at`.
    pub fn of(at: &Path) -> std::io::Result<Self> {
        let mut stats = BTreeMap::new();
        walk(at, String::new(), &mut stats)?;
        Ok(Self(
            serde_json::to_string(&stats).expect("a map of stats always serializes"),
        ))
    }

    /// whether the copy at `at` still stats as these say: nothing added, lost or written.
    pub fn hold(&self, at: &Path) -> bool {
        Self::of(at).is_ok_and(|now| now == *self)
    }
}

fn walk(
    at: &Path,
    name: String,
    stats: &mut BTreeMap<String, shikumi_stat::Stat>,
) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(at)?;
    stats.insert(name.clone(), shikumi_stat::Stat::of(&metadata));
    if metadata.is_dir() {
        for entry in std::fs::read_dir(at)? {
            let entry = entry?;
            let child = format!("{name}/{}", entry.file_name().to_string_lossy());
            walk(&entry.path(), child, stats)?;
        }
    }
    Ok(())
}

// the column holds the encoding `of` gives, read back as it was written.
impl ToSql for CopyStats {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.0.to_sql()
    }
}

impl FromSql for CopyStats {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        String::column_result(value).map(Self)
    }
}

/// what the cache holds at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachedKind {
    /// a unit's output, the tree its program left.
    Output,
    /// a session's snapshot, a NAR in a file, which a seed unpacks.
    Snapshot,
}

// the column's encoding, which the schema's migration fixed.
impl ToSql for CachedKind {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(match self {
            Self::Output => 0,
            Self::Snapshot => 1,
        }))
    }
}

impl FromSql for CachedKind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_i64()? {
            0 => Ok(Self::Output),
            1 => Ok(Self::Snapshot),
            other => Err(FromSqlError::OutOfRange(other)),
        }
    }
}

/// a path the cache is home to, as its row has it: what it is, the hash it's addressed with, its
/// bytes, its references, the stats its copy was recorded with, and where its copy is in the
/// front tier until the owner lands it in the disk tier at its stable name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cached {
    pub path: StorePath,
    pub kind: CachedKind,
    /// the NAR hash the path is addressed with, which a landing copy and a seed are held to.
    pub nar_hash: Sha256,
    /// the bytes its copy takes, which the disk tier's bound counts.
    pub bytes: u64,
    pub references: Vec<StorePath>,
    /// the stats its current copy was recorded with: a copy whose files don't stat as these say
    /// is one something changed, and isn't read.
    pub stats: CopyStats,
    /// its copy in the front tier, until the owner lands it; none once it's at its stable name.
    pub front: Option<PathBuf>,
}

impl Cached {
    /// where its copy is: the front tier's, or its stable name in `cache`.
    pub fn copy(&self, cache: &CacheDir) -> PathBuf {
        copy_of(cache, &self.path, self.front.as_ref())
    }
}

/// where a path's copy is and what it takes: what landing and eviction read of a row, without
/// its references or its stats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedCopy {
    pub path: StorePath,
    pub bytes: u64,
    /// its copy in the front tier, until the owner lands it.
    pub front: Option<PathBuf>,
}

impl CachedCopy {
    /// where its copy is: the front tier's, or its stable name in `cache`.
    pub fn copy(&self, cache: &CacheDir) -> PathBuf {
        copy_of(cache, &self.path, self.front.as_ref())
    }
}

fn copy_of(cache: &CacheDir, path: &StorePath, front: Option<&PathBuf>) -> PathBuf {
    front.cloned().unwrap_or_else(|| cache.named(path))
}

/// where a path's bytes are, its record and its row read together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Homed {
    /// the store, which holds or lost its bytes; whatever row a build before left isn't read.
    Store,
    /// Shikumi's own cache, with its row where it has one: a record saying the cache with no
    /// row is a path whose copy was let go.
    Cache(Option<Cached>),
}

/// one row as the table holds it.
type Row = (
    String,
    CachedKind,
    Vec<u8>,
    i64,
    String,
    CopyStats,
    Option<String>,
);

impl Read<'_> {
    /// the rows of whichever of `paths` the cache is home to.
    pub fn cached<'p>(
        &self,
        paths: impl IntoIterator<Item = &'p StorePath>,
    ) -> Result<HashMap<StorePath, Cached>, StateError> {
        let mut statement = self
            .connection
            .prepare_cached(
                "SELECT path, kind, nar_hash, bytes, refs, stats, front FROM cached
                 WHERE path = ?1",
            )
            .map_err(self.fail("prepare a cache lookup"))?;
        let mut found = HashMap::new();
        for path in paths {
            let mut rows = statement
                .query_map([path.base_name()], row)
                .map_err(self.fail("look up the cache"))?;
            if let Some(row) = rows.next() {
                let cached = self.parse(row.map_err(self.fail("read a cache row"))?)?;
                found.insert(path.clone(), cached);
            }
        }
        Ok(found)
    }

    /// each of `paths`' home, the one rule every reader of a location goes by: a record names one
    /// home, and a path with no record, a node or a snapshot, is the cache's where it has a row
    /// and the store's otherwise.
    pub fn homes(&self, paths: &[StorePath]) -> Result<HashMap<StorePath, Homed>, StateError> {
        let records = self.outputs(paths)?;
        let mut rows = self.cached(paths)?;
        Ok(paths
            .iter()
            .map(|path| {
                let home = match records.get(path).map(|record| record.facts.home) {
                    Some(crate::Home::Store) => Homed::Store,
                    Some(crate::Home::Cache) => Homed::Cache(rows.remove(path)),
                    None => rows
                        .remove(path)
                        .map_or(Homed::Store, |row| Homed::Cache(Some(row))),
                };
                (path.clone(), home)
            })
            .collect())
    }

    /// every path whose copy has landed in the disk tier, with its bytes, by path: what the disk
    /// tier's eviction counts and chooses from. a copy still in the front tier is memory's, not
    /// the disk tier's, and isn't the disk tier's to let go.
    pub fn landed_copies(&self) -> Result<Vec<CachedCopy>, StateError> {
        self.copies("SELECT path, bytes, front FROM cached WHERE front IS NULL ORDER BY path")
    }

    /// every output whose copy is still in the front tier, by path, found through the index on
    /// fronts, so its cost grows with what's waiting to land rather than with the cache: what the
    /// owner lands, and what it keeps of the front tier.
    pub fn cached_in_front(&self) -> Result<Vec<CachedCopy>, StateError> {
        self.copies(
            "SELECT path, bytes, front FROM cached INDEXED BY cached_in_front
             WHERE front IS NOT NULL ORDER BY path",
        )
    }

    /// the cache's rows whose copies were written unsynced in the boot `boot`, by path, found
    /// through the index on the mark: what the upkeep syncs.
    pub fn unsynced_in(&self, boot: &str) -> Result<Vec<StorePath>, StateError> {
        let rows: Vec<String> = self
            .connection
            .prepare_cached(
                "SELECT path FROM cached INDEXED BY cached_unsynced WHERE unsynced = ?1
                 ORDER BY path",
            )
            .map_err(self.fail("prepare the cache's unsynced rows"))?
            .query_map([boot], |row| row.get(0))
            .map_err(self.fail("list the cache's unsynced rows"))?
            .collect::<Result<_, _>>()
            .map_err(self.fail("read a cache row"))?;
        rows.iter().map(|path| self.row_path(path)).collect()
    }

    /// the boot the cache's row of `path` was written unsynced in; none where it's synced or the
    /// cache has no row of it.
    pub fn unsynced_boot(&self, path: &StorePath) -> Result<Option<String>, StateError> {
        use rusqlite::OptionalExtension;
        self.connection
            .prepare_cached("SELECT unsynced FROM cached WHERE path = ?1")
            .map_err(self.fail("prepare a cache row's sync mark"))?
            .query_row([path.base_name()], |row| row.get(0))
            .optional()
            .map(Option::flatten)
            .map_err(self.fail("read a cache row's sync mark"))
    }

    fn copies(&self, query: &str) -> Result<Vec<CachedCopy>, StateError> {
        let rows: Vec<(String, i64, Option<String>)> = self
            .connection
            .prepare_cached(query)
            .map_err(self.fail("prepare the cache's copies"))?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(self.fail("list the cache's copies"))?
            .collect::<Result<_, _>>()
            .map_err(self.fail("read a cache row"))?;
        rows.into_iter()
            .map(|(path, bytes, front)| {
                Ok(CachedCopy {
                    bytes: self.row_bytes(&path, bytes)?,
                    path: self.row_path(&path)?,
                    front: front.map(PathBuf::from),
                })
            })
            .collect()
    }

    /// every row of the cache, by path, references and stats included.
    pub fn all_cached(&self) -> Result<Vec<Cached>, StateError> {
        let rows: Vec<Row> = self
            .connection
            .prepare_cached(
                "SELECT path, kind, nar_hash, bytes, refs, stats, front FROM cached ORDER BY path",
            )
            .map_err(self.fail("prepare the cache's listing"))?
            .query_map([], row)
            .map_err(self.fail("list the cache"))?
            .collect::<Result<_, _>>()
            .map_err(self.fail("read a cache row"))?;
        rows.into_iter().map(|row| self.parse(row)).collect()
    }

    /// every worktree the registry names, by its root generations' directory.
    pub fn worktrees(&self) -> Result<Vec<PathBuf>, StateError> {
        self.connection
            .prepare_cached("SELECT roots FROM worktrees ORDER BY roots")
            .map_err(self.fail("prepare the worktrees' listing"))?
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(self.fail("list the worktrees"))?
            .map(|row| row.map(PathBuf::from))
            .collect::<Result<_, _>>()
            .map_err(self.fail("read a worktree"))
    }

    fn broken(&self, detail: String) -> StateError {
        StateError::Row {
            path: self.path.to_owned(),
            detail,
        }
    }

    /// a path a cache row names, by its base name.
    fn row_path(&self, name: &str) -> Result<StorePath, StateError> {
        StorePath::from_base_name(name)
            .map_err(|error| self.broken(format!("a cache row names '{name}': {error}")))
    }

    fn row_bytes(&self, path: &str, bytes: i64) -> Result<u64, StateError> {
        u64::try_from(bytes)
            .map_err(|_| self.broken(format!("{path}'s cache row says {bytes} bytes")))
    }

    fn parse(
        &self,
        (path, kind, nar_hash, bytes, refs, stats, front): Row,
    ) -> Result<Cached, StateError> {
        Ok(Cached {
            kind,
            nar_hash: nar_hash.try_into().map(Sha256::from_bytes).map_err(|_| {
                self.broken(format!(
                    "{path}'s cache row has a NAR hash that isn't 32 bytes"
                ))
            })?,
            bytes: self.row_bytes(&path, bytes)?,
            references: refs
                .lines()
                .map(|name| self.row_path(name))
                .collect::<Result<_, _>>()?,
            stats,
            front: front.map(PathBuf::from),
            path: self.row_path(&path)?,
        })
    }
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

impl Write<'_> {
    /// records each of `cached` as the cache's, replacing what was recorded for its path: a later
    /// build's copy of one path is as good as an earlier one's, and only one is named.
    pub fn record_cached(&self, cached: &[Cached]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Cached, || {
            let mut statement = self
                .connection
                .prepare_cached(
                    "INSERT INTO cached (path, kind, nar_hash, bytes, refs, stats, front)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT (path) DO UPDATE SET kind = excluded.kind,
                         nar_hash = excluded.nar_hash, bytes = excluded.bytes,
                         refs = excluded.refs, stats = excluded.stats, front = excluded.front",
                )
                .map_err(self.fail("prepare a cache record"))?;
            for one in cached {
                let mut refs = String::new();
                for reference in &one.references {
                    refs.push_str(reference.base_name());
                    refs.push('\n');
                }
                statement
                    .execute(rusqlite::params![
                        one.path.base_name(),
                        one.kind,
                        one.nar_hash.as_bytes().as_slice(),
                        i64::try_from(one.bytes).unwrap_or(i64::MAX),
                        refs,
                        one.stats,
                        one.front.as_ref().map(|front| front.to_string_lossy()),
                    ])
                    .map_err(self.fail("record a cache row"))?;
            }
            Ok(())
        })
    }

    /// records `path` landed at its stable name with the stats `stats` of its copy there, if its
    /// row still names the front-tier copy `front` the owner copied: a row a later build replaced
    /// names that build's copy, which this landing says nothing of. returns whether it landed.
    pub fn land_cached(
        &self,
        path: &StorePath,
        front: &Path,
        stats: &CopyStats,
    ) -> Result<bool, StateError> {
        self.writing(crate::durability::Kind::Cached, || {
            let changed = self
                .connection
                .prepare_cached(
                    "UPDATE cached SET front = NULL, stats = ?3 WHERE path = ?1 AND front = ?2",
                )
                .map_err(self.fail("prepare a landing"))?
                .execute(rusqlite::params![
                    path.base_name(),
                    front.to_string_lossy(),
                    stats
                ])
                .map_err(self.fail("record a landing"))?;
            Ok(changed == 1)
        })
    }

    /// marks the cache's rows of `paths` unsynced, their copies written in the boot `boot` with no
    /// sync, or confirms them synced where `boot` is none.
    pub fn mark_unsynced(&self, paths: &[StorePath], boot: Option<&str>) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Cached, || {
            let mut statement = self
                .connection
                .prepare_cached("UPDATE cached SET unsynced = ?2 WHERE path = ?1")
                .map_err(self.fail("prepare a cache row's sync mark"))?;
            for path in paths {
                statement
                    .execute(rusqlite::params![path.base_name(), boot])
                    .map_err(self.fail("mark a cache row's sync"))?;
            }
            Ok(())
        })
    }

    /// forgets the cache's rows of `paths`, whose copies are gone or were let go.
    pub fn forget_cached(&self, paths: &[StorePath]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Cached, || {
            let mut statement = self
                .connection
                .prepare_cached("DELETE FROM cached WHERE path = ?1")
                .map_err(self.fail("prepare a cache row's removal"))?;
            for path in paths {
                statement
                    .execute([path.base_name()])
                    .map_err(self.fail("forget a cache row"))?;
            }
            Ok(())
        })
    }

    /// names the worktree whose generations are in `roots` in the registry eviction reads.
    pub fn register_worktree(&self, roots: &Path) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Worktrees, || {
            self.connection
                .prepare_cached("INSERT INTO worktrees (roots) VALUES (?1) ON CONFLICT DO NOTHING")
                .map_err(self.fail("prepare a worktree's registration"))?
                .execute([roots.to_string_lossy()])
                .map_err(self.fail("register a worktree"))?;
            Ok(())
        })
    }

    /// takes `roots` out of the registry, once its directory is gone.
    pub fn forget_worktree(&self, roots: &Path) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Worktrees, || {
            self.connection
                .prepare_cached("DELETE FROM worktrees WHERE roots = ?1")
                .map_err(self.fail("prepare a worktree's removal"))?
                .execute([roots.to_string_lossy()])
                .map_err(self.fail("forget a worktree"))?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    // a relative cache home is ignored as an unset or empty one is, and the home comes from `HOME`.
    #[test]
    fn a_relative_cache_home_is_ignored() {
        let base =
            |cache: Option<&str>| cache_home_from(cache.map(Into::into), Some("/home/u".into()));
        assert_eq!(base(Some("/c")), Some(PathBuf::from("/c")));
        assert_eq!(
            base(Some("work/cache")),
            Some(PathBuf::from("/home/u/.cache"))
        );
        assert_eq!(base(Some("")), Some(PathBuf::from("/home/u/.cache")));
        assert_eq!(base(None), Some(PathBuf::from("/home/u/.cache")));
        assert_eq!(cache_home_from(None, None), None);
    }

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    /// stats of a copy that's a file holding `text`, which no test reads back.
    fn stats(text: &str) -> CopyStats {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), text).unwrap();
        CopyStats::of(file.path()).unwrap()
    }

    fn cached(name: &str, front: Option<&str>) -> Cached {
        Cached {
            path: path(name),
            kind: if name == "snap" {
                CachedKind::Snapshot
            } else {
                CachedKind::Output
            },
            nar_hash: Sha256::from_bytes([4; 32]),
            bytes: 11,
            references: vec![path("dep")],
            stats: stats(""),
            front: front.map(PathBuf::from),
        }
    }

    // a row marked unsynced reads back with the boot it was written in, is listed only for that
    // boot, keeps its mark when it's recorded again, and reads as synced once it's confirmed; a
    // row recorded with no mark is synced.
    #[test]
    fn an_unsynced_row_reads_back_with_its_boot_until_it_s_confirmed() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let (snap, out) = (cached("snap", None), cached("out", None));
        database
            .write({
                let (rows, marked) = (vec![snap.clone(), out.clone()], vec![snap.path.clone()]);
                move |write| {
                    write.record_cached(&rows)?;
                    write.mark_unsynced(&marked, Some("boot-a"))
                }
            })
            .unwrap();
        let read = |boot: &str| database.read(|read| read.unsynced_in(boot)).unwrap();
        assert_eq!(read("boot-a"), std::slice::from_ref(&snap.path));
        assert_eq!(read("boot-b"), Vec::<StorePath>::new());
        let boot_of = |of: &StorePath| database.read(|read| read.unsynced_boot(of)).unwrap();
        assert_eq!(boot_of(&snap.path).as_deref(), Some("boot-a"));
        assert_eq!(boot_of(&out.path), None);
        database
            .write({
                let rows = vec![snap.clone()];
                move |write| write.record_cached(&rows)
            })
            .unwrap();
        assert_eq!(boot_of(&snap.path).as_deref(), Some("boot-a"));
        database
            .write({
                let paths = vec![snap.path.clone()];
                move |write| write.mark_unsynced(&paths, None)
            })
            .unwrap();
        assert_eq!(boot_of(&snap.path), None);
        assert_eq!(read("boot-a"), Vec::<StorePath>::new());
    }

    // a landing names the copy it landed: a later build that recorded its own front-tier copy of
    // the path meanwhile keeps its row, since the owner's copy says nothing of the later bytes.
    #[test]
    fn a_landing_applies_only_to_the_copy_it_copied() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let first = cached("out", Some("/shm/a/out"));
        let snap = cached("snap", None);
        database
            .write({
                let rows = vec![first.clone(), snap.clone()];
                move |write| write.record_cached(&rows)
            })
            .unwrap();
        let later = cached("out", Some("/shm/b/out"));
        database
            .write({
                let later = later.clone();
                move |write| write.record_cached(std::slice::from_ref(&later))
            })
            .unwrap();
        let landed_stats = stats("landed");
        let (stale, fresh) = database
            .write({
                let (out, one, two) = (first.path.clone(), stats("one"), landed_stats.clone());
                move |write| {
                    Ok((
                        write.land_cached(&out, Path::new("/shm/a/out"), &one)?,
                        write.land_cached(&out, Path::new("/shm/b/out"), &two)?,
                    ))
                }
            })
            .unwrap();
        assert!(!stale, "a landing of a replaced copy changed the row");
        assert!(fresh);
        let rows = database.read(|read| read.all_cached()).unwrap();
        let landed = Cached {
            stats: landed_stats,
            front: None,
            ..later
        };
        assert_eq!(rows, [landed, snap]);
    }

    // only an output's copy is ever in the front tier: a snapshot row naming one is refused, and
    // the narrow reads give each row's copy and bytes, the front tier's alone where asked.
    #[test]
    fn only_an_output_has_a_front_and_the_narrow_reads_find_each_copy() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let refused = database.write(|write| write.record_cached(&[cached("snap", Some("/s"))]));
        assert!(refused.is_err(), "a snapshot row with a front was recorded");
        database
            .write(|write| {
                write.record_cached(&[
                    cached("snap", None),
                    cached("out", Some("/shm/a/out")),
                    cached("landed", None),
                ])
            })
            .unwrap();
        let copy = |name: &str, front: Option<&str>| CachedCopy {
            path: path(name),
            bytes: 11,
            front: front.map(PathBuf::from),
        };
        assert_eq!(
            database.read(|read| read.cached_in_front()).unwrap(),
            [copy("out", Some("/shm/a/out"))]
        );
        assert_eq!(
            database.read(|read| read.landed_copies()).unwrap(),
            [copy("landed", None), copy("snap", None)]
        );
    }

    // a record names one home whatever row a build before left, and a path with no record is
    // the cache's where it has a row and the store's otherwise.
    #[test]
    fn a_record_names_a_path_s_home_and_a_row_names_one_without_a_record() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let recorded = |name: &str, home: crate::Home| crate::OutputRecord {
            path: path(name),
            facts: crate::Facts {
                provenance: crate::Provenance::Built,
                nar_hash: Sha256::from_bytes([4; 32]),
                redistribution: crate::Redistribution::Allowed,
                family: None,
                home,
            },
        };
        let records = [
            recorded("store-with-row", crate::Home::Store),
            recorded("cache-without-row", crate::Home::Cache),
        ];
        database
            .write(move |write| {
                write.record_outputs(&records)?;
                write.record_cached(&[cached("store-with-row", None), cached("node", None)])
            })
            .unwrap();
        let asked = ["store-with-row", "cache-without-row", "node", "nothing"].map(path);
        let homes = database.read(|read| read.homes(&asked)).unwrap();
        assert_eq!(homes[&asked[0]], Homed::Store);
        assert_eq!(homes[&asked[1]], Homed::Cache(None));
        assert!(matches!(&homes[&asked[2]], Homed::Cache(Some(row)) if row.path == asked[2]));
        assert_eq!(homes[&asked[3]], Homed::Store);
    }

    #[test]
    fn a_worktree_registered_twice_is_named_once_until_forgotten() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        database
            .write(|write| {
                write.register_worktree(Path::new("/w/.shikumi/roots"))?;
                write.register_worktree(Path::new("/w/.shikumi/roots"))?;
                write.register_worktree(Path::new("/v/.shikumi/roots"))
            })
            .unwrap();
        assert_eq!(
            database.read(|read| read.worktrees()).unwrap(),
            [
                PathBuf::from("/v/.shikumi/roots"),
                PathBuf::from("/w/.shikumi/roots")
            ]
        );
        database
            .write(|write| write.forget_worktree(Path::new("/v/.shikumi/roots")))
            .unwrap();
        assert_eq!(
            database.read(|read| read.worktrees()).unwrap(),
            [PathBuf::from("/w/.shikumi/roots")]
        );
    }
}
