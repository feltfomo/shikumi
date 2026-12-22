//! where the cache lives on disk, and its rows in the user's state database.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use rusqlite::types::{FromSql, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use shikumi_derivation::{Sha256, StorePath};
use shikumi_state::{Database, Home, Kind, Read, StateError, Write};

// what's in the cache's directory. each name's accessor on [`CacheDir`] says what it's for.
const NAMED: &str = "named";
const LEASES: &str = "leases";
const LOCKS: &str = "locks";
const LANDING: &str = "landing";
const LANDING_LOCK: &str = "landing.lock";
const SESSIONS: &str = "sessions";

/// this generation's cache directory, under `$XDG_CACHE_HOME/shikumi`, or `~/.cache/shikumi` when
/// that's unset, beside the context cache.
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

    /// the directory for this user, under [`shikumi_state::user_caches`].
    pub fn for_user() -> Result<Self, StateError> {
        Ok(Self::in_caches(&shikumi_state::user_caches()?))
    }

    /// the cache in the cache home `base`, where [`CacheDir::for_user`] finds it when `base` is
    /// the home the environment names.
    pub fn in_home(base: &Path) -> Self {
        Self::in_caches(&shikumi_state::caches_in(base))
    }

    fn in_caches(caches: &Path) -> Self {
        Self::new(shikumi_state::generation::within(caches))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `path`'s stable name, which everything outside a build that names the output names. it's the
    /// disk tier's copy once the owner has landed it, and until then a link to the front tier's.
    pub fn named(&self, path: &StorePath) -> PathBuf {
        self.root.join(NAMED).join(path.base_name())
    }

    /// the directory of stable names.
    pub fn names(&self) -> PathBuf {
        self.root.join(NAMED)
    }

    /// the directory of leases, one locked file for each holder, listing what it holds. for a
    /// reader, such as a build or a publish, that's the paths whose copies it may read, in either
    /// tier. for a hand-over, it's the directories it's moving into the front tier.
    pub fn leases(&self) -> PathBuf {
        self.root.join(LEASES)
    }

    /// `path`'s lock, held by whoever puts, replaces or removes its copy or its stable name.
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

    /// where every worktree's warm sessions rest, each worktree's in a directory of its own, so a
    /// worktree links or adopts another's slot by a link or a rename on one filesystem.
    pub fn sessions(&self) -> PathBuf {
        self.root.join(SESSIONS)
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

/// Shikumi's cache: its directory, and the database its rows are in. everything that reads the two
/// together takes this, so no caller can pair one user's directory with another's rows.
#[derive(Debug, Clone)]
pub struct Cache {
    pub dir: CacheDir,
    pub database: Database,
}

impl Cache {
    pub fn new(dir: CacheDir, database: Database) -> Self {
        Self { dir, database }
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

/// a path the cache is home to, as its row has it: a unit's output, a node a build wrote, or a
/// download. its copy is in the front tier until the owner lands it in the disk tier at its stable
/// name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cached {
    pub path: StorePath,
    /// the NAR hash the path is addressed with, which a landing copy is held to.
    pub nar_hash: Sha256,
    /// the bytes its copy takes, which the disk tier's bound counts.
    pub bytes: u64,
    pub references: Vec<StorePath>,
    /// the stats its current copy was recorded with. a copy whose files don't stat as these say
    /// is one something changed, and isn't read.
    pub stats: CopyStats,
    /// its copy in the front tier, until the owner lands it. none once it's at its stable name.
    pub front: Option<PathBuf>,
}

impl Cached {
    /// the row of `path`, whose copy at `front` nothing has hashed yet and refers to nothing, as
    /// what a fetch gives does.
    pub(crate) fn hashed(path: StorePath, front: &Path) -> std::io::Result<Self> {
        let mut hashing = shikumi_derivation::Hashing::new(std::io::sink());
        shikumi_derivation::dump_into(front, &mut hashing)?;
        let (nar_hash, bytes, _) = hashing.finish();
        Ok(Self {
            path,
            nar_hash,
            bytes,
            references: Vec::new(),
            stats: CopyStats::of(front)?,
            front: Some(front.to_owned()),
        })
    }

    /// where its copy is: the front tier's, or its stable name in `cache`.
    pub fn copy(&self, cache: &CacheDir) -> PathBuf {
        copy_of(cache, &self.path, self.front.as_ref())
    }

    /// whether its copy is there as it was recorded. that costs a stat of each of its files, or a
    /// hash of a copy a landing moved and never recorded, whose stats the move changed.
    pub fn holds(&self, cache: &CacheDir) -> bool {
        let at = self.copy(cache);
        self.stats.hold(&at)
            || self.front.as_ref().is_some_and(|front| *front != at)
                && hash_in_place(&at).is_ok_and(|hash| hash == self.nar_hash)
    }
}

/// where a path's copy is and what it takes. it's what landing and eviction read of a row,
/// without its references or its stats.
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
    let named = cache.named(path);
    match front {
        Some(front) if !moved(front, &named) => front.clone(),
        _ => named,
    }
}

/// whether a landing moved the front-tier copy `front` to its stable name `named` and died before
/// its row said so, which leaves the row's only bytes there.
pub(crate) fn moved(front: &Path, named: &Path) -> bool {
    // the exchange that moves a directory over the link to it leaves that link, for a moment, where
    // the copy was.
    let gone = std::fs::symlink_metadata(front)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        || links_to(front, front);
    gone && std::fs::symlink_metadata(named).is_ok() && !links_to(named, front)
}

/// whether what's at `at` is a link to `target`.
pub(crate) fn links_to(at: &Path, target: &Path) -> bool {
    std::fs::read_link(at).is_ok_and(|to| to == target)
}

pub(crate) fn hash_in_place(at: &Path) -> std::io::Result<Sha256> {
    let mut hashing = shikumi_derivation::Hashing::new(std::io::sink());
    shikumi_derivation::dump_into(at, &mut hashing)?;
    Ok(hashing.finish().0)
}

/// where a path's bytes are, its record and its row read together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Homed {
    /// the store, which holds or lost its bytes. whatever row a build before left isn't read.
    Store,
    /// Shikumi's own cache, with its row where it has one. a record saying the cache with no
    /// row is a path whose copy was let go.
    Cache(Option<Cached>),
}

/// one row as the table holds it.
type Row = (String, Vec<u8>, i64, String, CopyStats, Option<String>);

/// the cache's rows, as a read of the state database gives them. they're the user's, so a second
/// worktree finds what the first made.
pub(crate) trait CacheRead {
    /// the rows of whichever of `paths` the cache is home to.
    fn cached<'p>(
        &self,
        paths: impl IntoIterator<Item = &'p StorePath>,
    ) -> Result<HashMap<StorePath, Cached>, StateError>;

    /// each of `paths`' home, by the one rule every reader of a location goes by. a record names
    /// one home. a path with no record, such as a node, is the cache's where it has a row and the
    /// store's otherwise.
    fn homes(&self, paths: &[StorePath]) -> Result<HashMap<StorePath, Homed>, StateError>;

    /// every path whose copy has landed in the disk tier, with its bytes, by path. it's what the
    /// disk tier's eviction counts and chooses from. a copy still in the front tier is memory's,
    /// not the disk tier's, and isn't the disk tier's to let go.
    fn landed_copies(&self) -> Result<Vec<CachedCopy>, StateError>;

    /// every path whose copy is still in the front tier, by path, found through the index on
    /// fronts, so its cost grows with what's waiting to land rather than with the cache. it's what
    /// the owner lands, and what it keeps of the front tier.
    fn cached_in_front(&self) -> Result<Vec<CachedCopy>, StateError>;

    /// every worktree the registry names, by its root generations' directory.
    fn worktrees(&self) -> Result<Vec<PathBuf>, StateError>;
}

impl CacheRead for Read<'_> {
    fn cached<'p>(
        &self,
        paths: impl IntoIterator<Item = &'p StorePath>,
    ) -> Result<HashMap<StorePath, Cached>, StateError> {
        self.each(
            "look up the cache",
            "SELECT path, nar_hash, bytes, refs, stats, front FROM cached WHERE path = ?1",
            paths,
            row,
        )?
        .into_iter()
        .map(|(path, found)| Ok((path, parse(self, found)?)))
        .collect()
    }

    fn homes(&self, paths: &[StorePath]) -> Result<HashMap<StorePath, Homed>, StateError> {
        let records = self.outputs(paths)?;
        let mut rows = self.cached(paths)?;
        Ok(paths
            .iter()
            .map(|path| {
                let home = match records.get(path).map(|record| record.facts.home) {
                    Some(Home::Store) => Homed::Store,
                    Some(Home::Cache) => Homed::Cache(rows.remove(path)),
                    None => rows
                        .remove(path)
                        .map_or(Homed::Store, |row| Homed::Cache(Some(row))),
                };
                (path.clone(), home)
            })
            .collect())
    }

    fn landed_copies(&self) -> Result<Vec<CachedCopy>, StateError> {
        copies(
            self,
            "SELECT path, bytes, front FROM cached WHERE front IS NULL ORDER BY path",
        )
    }

    fn cached_in_front(&self) -> Result<Vec<CachedCopy>, StateError> {
        copies(
            self,
            "SELECT path, bytes, front FROM cached INDEXED BY cached_in_front
             WHERE front IS NOT NULL ORDER BY path",
        )
    }

    fn worktrees(&self) -> Result<Vec<PathBuf>, StateError> {
        self.reading(
            "prepare the worktrees' listing",
            "SELECT roots FROM worktrees ORDER BY roots",
        )?
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(self.fail("list the worktrees"))?
        .map(|row| row.map(PathBuf::from))
        .collect::<Result<_, _>>()
        .map_err(self.fail("read a worktree"))
    }
}

fn copies(read: &Read<'_>, query: &str) -> Result<Vec<CachedCopy>, StateError> {
    let rows: Vec<(String, i64, Option<String>)> = read
        .reading("prepare the cache's copies", query)?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(read.fail("list the cache's copies"))?
        .collect::<Result<_, _>>()
        .map_err(read.fail("read a cache row"))?;
    rows.into_iter()
        .map(|(path, bytes, front)| {
            Ok(CachedCopy {
                bytes: row_bytes(read, &path, bytes)?,
                path: row_path(read, &path)?,
                front: front.map(PathBuf::from),
            })
        })
        .collect()
}

fn broken(read: &Read<'_>, detail: String) -> StateError {
    StateError::Row {
        path: read.path().to_owned(),
        detail,
    }
}

/// a path a cache row names, by its base name.
fn row_path(read: &Read<'_>, name: &str) -> Result<StorePath, StateError> {
    StorePath::from_base_name(name)
        .map_err(|error| broken(read, format!("a cache row names '{name}': {error}")))
}

fn row_bytes(read: &Read<'_>, path: &str, bytes: i64) -> Result<u64, StateError> {
    u64::try_from(bytes).map_err(|_| broken(read, format!("{path}'s cache row says {bytes} bytes")))
}

fn parse(
    read: &Read<'_>,
    (path, nar_hash, bytes, refs, stats, front): Row,
) -> Result<Cached, StateError> {
    Ok(Cached {
        nar_hash: nar_hash.try_into().map(Sha256::from_bytes).map_err(|_| {
            broken(
                read,
                format!("{path}'s cache row has a NAR hash that isn't 32 bytes"),
            )
        })?,
        bytes: row_bytes(read, &path, bytes)?,
        references: refs
            .lines()
            .map(|name| row_path(read, name))
            .collect::<Result<_, _>>()?,
        stats,
        front: front.map(PathBuf::from),
        path: row_path(read, &path)?,
    })
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

/// the writes of the cache's rows, each declaring its kind to the state database.
pub(crate) trait CacheWrite {
    /// records each of `cached` as the cache's, replacing what was recorded for its path. a later
    /// build's copy of one path is as good as an earlier one's, and only one is named.
    fn record_cached(&self, cached: &[Cached]) -> Result<(), StateError>;

    /// records `path` landed at its stable name with the stats `stats` of its copy there, if its
    /// row still names the front-tier copy `front` the owner copied. a row a later build replaced
    /// names that build's copy, which this landing says nothing of. returns whether it landed.
    fn land_cached(
        &self,
        path: &StorePath,
        front: &Path,
        stats: &CopyStats,
    ) -> Result<bool, StateError>;

    /// forgets the cache's rows of `paths`, whose copies are gone or were let go.
    fn forget_cached(&self, paths: &[StorePath]) -> Result<(), StateError>;

    /// takes `roots` out of the registry, once its directory is gone.
    fn forget_worktree(&self, roots: &Path) -> Result<(), StateError>;
}

impl CacheWrite for Write<'_> {
    fn record_cached(&self, cached: &[Cached]) -> Result<(), StateError> {
        self.writing(Kind::Cached, |statements| {
            let mut statement = statements.prepare(
                "prepare a cache record",
                "INSERT INTO cached (path, nar_hash, bytes, refs, stats, front)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (path) DO UPDATE SET nar_hash = excluded.nar_hash,
                         bytes = excluded.bytes,
                         refs = excluded.refs, stats = excluded.stats, front = excluded.front",
            )?;
            for one in cached {
                let mut refs = String::new();
                for reference in &one.references {
                    refs.push_str(reference.base_name());
                    refs.push('\n');
                }
                statement
                    .execute(rusqlite::params![
                        one.path.base_name(),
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

    fn land_cached(
        &self,
        path: &StorePath,
        front: &Path,
        stats: &CopyStats,
    ) -> Result<bool, StateError> {
        self.writing(Kind::Cached, |statements| {
            let changed = statements
                .prepare(
                    "prepare a landing",
                    "UPDATE cached SET front = NULL, stats = ?3 WHERE path = ?1 AND front = ?2",
                )?
                .execute(rusqlite::params![
                    path.base_name(),
                    front.to_string_lossy(),
                    stats
                ])
                .map_err(self.fail("record a landing"))?;
            Ok(changed == 1)
        })
    }

    fn forget_cached(&self, paths: &[StorePath]) -> Result<(), StateError> {
        self.writing(Kind::Cached, |statements| {
            let mut statement = statements.prepare(
                "prepare a cache row's removal",
                "DELETE FROM cached WHERE path = ?1",
            )?;
            for path in paths {
                statement
                    .execute([path.base_name()])
                    .map_err(self.fail("forget a cache row"))?;
            }
            Ok(())
        })
    }

    fn forget_worktree(&self, roots: &Path) -> Result<(), StateError> {
        self.writing(Kind::Worktrees, |statements| {
            statements
                .prepare(
                    "prepare a worktree's removal",
                    "DELETE FROM worktrees WHERE roots = ?1",
                )?
                .execute([roots.to_string_lossy()])
                .map_err(self.fail("forget a worktree"))?;
            Ok(())
        })
    }
}

/// names the worktree whose generations are in `roots` in the registry eviction reads, in
/// `write`'s transaction.
pub fn register_worktree(write: &Write<'_>, roots: &Path) -> Result<(), StateError> {
    write.writing(Kind::Worktrees, |statements| {
        statements
            .prepare(
                "prepare a worktree's registration",
                "INSERT INTO worktrees (roots) VALUES (?1) ON CONFLICT DO NOTHING",
            )?
            .execute([roots.to_string_lossy()])
            .map_err(write.fail("register a worktree"))?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{path, rows};
    use shikumi_state::Database;

    /// stats of a copy that's a file holding `text`, which no test reads back.
    fn stats(text: &str) -> CopyStats {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), text).unwrap();
        CopyStats::of(file.path()).unwrap()
    }

    fn cached(name: &str, front: Option<&str>) -> Cached {
        Cached {
            path: path(name),
            nar_hash: Sha256::from_bytes([4; 32]),
            bytes: 11,
            references: vec![path("dep")],
            stats: stats(""),
            front: front.map(PathBuf::from),
        }
    }

    // a landing names the copy it landed. a later build that recorded its own front-tier copy of
    // the path meanwhile keeps its row, since the owner's copy says nothing of the later bytes.
    #[test]
    fn a_landing_applies_only_to_the_copy_it_copied() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let first = cached("out", Some("/shm/a/out"));
        let other = cached("other", None);
        database
            .write({
                let rows = vec![first.clone(), other.clone()];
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
        let rows = rows(&database);
        let landed = Cached {
            stats: landed_stats,
            front: None,
            ..later
        };
        assert_eq!(rows, [other, landed]);
    }

    // the narrow reads give each row's copy and bytes, the front tier's alone where asked.
    #[test]
    fn the_narrow_reads_find_each_copy() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        database
            .write(|write| {
                write.record_cached(&[
                    cached("other", None),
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
            [copy("landed", None), copy("other", None)]
        );
    }

    // a record names one home whatever row a build before left, and a path with no record is
    // the cache's where it has a row and the store's otherwise.
    #[test]
    fn a_record_names_a_path_s_home_and_a_row_names_one_without_a_record() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let recorded = |name: &str, home: Home| shikumi_state::OutputRecord {
            path: path(name),
            facts: shikumi_state::Facts {
                provenance: shikumi_state::Provenance::Built,
                nar_hash: Sha256::from_bytes([4; 32]),
                redistribution: shikumi_state::Redistribution::Allowed,
                family: None,
                home,
            },
        };
        let records = [
            recorded("store-with-row", Home::Store),
            recorded("cache-without-row", Home::Cache),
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

    /// whether the commit of `write` alone waited for the disk.
    fn waits(
        database: &Database,
        write: impl FnOnce(&Write<'_>) -> Result<(), StateError> + Send + 'static,
    ) -> bool {
        let ((), times) = database.write_timed(write).unwrap();
        times.sync.0 != times.sync.1
    }

    // a lost row could leave a record naming a copy nothing says where to find, so a write of the
    // cache's rows waits for the disk. a lost registration is made again at the next build, so it
    // doesn't.
    #[test]
    fn a_row_waits_for_the_disk_and_a_registration_doesn_t() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let front = "/shm/a/out";
        let (row, landed) = (cached("out", Some(front)), stats("landed"));
        assert!(waits(&database, move |write| write.record_cached(&[row])));
        assert!(waits(&database, move |write| {
            assert!(write.land_cached(&path("out"), Path::new(front), &landed)?);
            Ok(())
        }));
        assert!(waits(&database, |write| write.forget_cached(&[path("out")])));
        let roots = Path::new("/w");
        assert!(!waits(&database, |write| register_worktree(write, roots)));
        assert!(!waits(&database, |write| write.forget_worktree(roots)));
    }

    // a user with neither variable set is told which one the cache reads. the environment is the
    // child's alone, so no other test sees it.
    #[test]
    fn a_missing_home_names_the_variables_the_cache_reads() {
        let ran = shikumi_testing::rerun(
            "index::tests::a_missing_home_names_the_variables_the_cache_reads_inside",
        )
        .env_remove("XDG_CACHE_HOME")
        .env_remove("HOME")
        .output()
        .unwrap();
        let (stdout, stderr) = (
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr),
        );
        assert!(
            ran.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{stderr}"
        );
    }

    #[test]
    #[ignore = "run with no home by a_missing_home_names_the_variables_the_cache_reads"]
    fn a_missing_home_names_the_variables_the_cache_reads_inside() {
        assert!(
            std::env::var_os("HOME").is_none(),
            "run only by the test that takes its home away"
        );
        assert_eq!(
            CacheDir::for_user().unwrap_err().to_string(),
            "neither XDG_CACHE_HOME nor HOME is set, so there's no directory for Shikumi's cache"
        );
    }

    // the output cache is under the cache home every cache of Shikumi's shares.
    #[test]
    fn the_user_s_cache_is_in_the_shared_cache_home() {
        let home = shikumi_state::cache_home().expect("a test runs with a home");
        assert!(CacheDir::for_user().unwrap().root().starts_with(home));
    }

    #[test]
    fn a_worktree_registered_twice_is_named_once_until_forgotten() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        database
            .write(|write| {
                register_worktree(write, Path::new("/w/.shikumi/roots"))?;
                register_worktree(write, Path::new("/w/.shikumi/roots"))?;
                register_worktree(write, Path::new("/v/.shikumi/roots"))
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
