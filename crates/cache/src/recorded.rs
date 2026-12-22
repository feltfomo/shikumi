//! the record of what Shikumi put in the Nix store: a row per path, with who added it, committed
//! before the add. so a crash leaves a row with no path and never a path with no row, and
//! everything Shikumi added can be found and freed.
//!
//! [`Recording`] is the one way an engine or an owner reaches its store, so no add of theirs goes
//! without its row, one another crate makes through it included.
//!
//! the table is `store_paths`, a path's base name and who added it, and any later generation can
//! read it. that one frees what this one added when it retires it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use rusqlite::types::{ToSql, ToSqlOutput};
use shikumi_derivation::{OutputName, StoreDerivation, StorePath};
use shikumi_state::{Database, Kind, Read, StateError, Write};
use shikumi_transport::{
    BuildTarget, ClientOptions, GcRoot, LocalRoots, NarReader, PathInfo, SourceNar, StoreTransport,
    Told, TransportError, Trust,
};

shikumi_closed::closed_set! {
    /// who added a path to the store. the column holds each one's place here.
    pub enum Adder {
        /// a build or a confirmation, on either executor.
        Build,
        /// the owner that finishes a build's bookkeeping.
        Owner,
    }
}

impl ToSql for Adder {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.index() as i64))
    }
}

/// a store whose every add has its rows first. only a path the store was found to lack gets one: a
/// path that was there already is someone else's to free.
#[derive(Debug)]
pub struct Recording<T> {
    store: Arc<T>,
    database: Database,
    adder: Adder,
    /// what's known of paths not added yet, so their add neither asks nor records again. an add
    /// takes its paths out.
    known: Mutex<HashMap<StorePath, Known>>,
}

/// what's known of a path before its add.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Known {
    /// a hold found the store lacks it.
    Lacking,
    /// its row is written.
    Recorded,
}

impl<T: StoreTransport + Sync> Recording<T> {
    pub fn new(store: Arc<T>, database: Database, adder: Adder) -> Self {
        Self {
            store,
            database,
            adder,
            known: Mutex::default(),
        }
    }

    fn known(&self) -> std::sync::MutexGuard<'_, HashMap<StorePath, Known>> {
        self.known
            .lock()
            .expect("no panic holds what's known of a path")
    }

    /// writes a row for each of `paths`, which the store lacks, in the caller's own transaction. so
    /// a unit whose commit comes right before its add makes no other. the transaction has to commit
    /// before the add, and an add of them then writes nothing.
    pub fn record_in(&self, write: &Write<'_>, paths: &[StorePath]) -> Result<(), StateError> {
        record(write, paths, self.adder)?;
        self.known()
            .extend(paths.iter().map(|path| (path.clone(), Known::Recorded)));
        Ok(())
    }

    /// commits a row for each of `paths` the store lacks and that has none.
    async fn record(&self, paths: Vec<StorePath>) -> Result<(), TransportError> {
        let (mut rows, mut unknown) = (Vec::new(), Vec::new());
        {
            let mut known = self.known();
            for path in paths {
                match known.remove(&path) {
                    Some(Known::Recorded) => {}
                    Some(Known::Lacking) => rows.push(path),
                    None => unknown.push(path),
                }
            }
        }
        if !unknown.is_empty() {
            let valid = self.store.query_valid(&unknown).await?;
            rows.extend(unknown.into_iter().filter(|path| !valid.contains(path)));
        }
        if rows.is_empty() {
            return Ok(());
        }
        let adder = self.adder;
        self.database
            .write_blocking(move |write| record(write, &rows, adder))
            .await
            .map_err(|error| TransportError::Io {
                path: self.database.path().to_owned(),
                source: std::io::Error::other(error.to_string()),
            })
    }
}

fn record(write: &Write<'_>, paths: &[StorePath], adder: Adder) -> Result<(), StateError> {
    write.writing(Kind::StorePaths, |statements| {
        let mut statement = statements.prepare(
            "prepare a store path's record",
            "INSERT INTO store_paths (path, adder) VALUES (?1, ?2)
                 ON CONFLICT (path) DO UPDATE SET adder = excluded.adder",
        )?;
        for path in paths {
            statement
                .execute(rusqlite::params![path.base_name(), adder])
                .map_err(write.fail("record a store path"))?;
        }
        Ok(())
    })
}

/// every path Shikumi put in the store, by path.
pub fn store_paths(read: &Read<'_>) -> Result<BTreeSet<StorePath>, StateError> {
    let mut statement = read.reading(
        "prepare the store paths' listing",
        "SELECT path FROM store_paths ORDER BY path",
    )?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(read.fail("list the store paths"))?;
    names
        .map(|name| {
            let name = name.map_err(read.fail("read a store path's record"))?;
            StorePath::from_base_name(&name).map_err(|error| StateError::Row {
                path: read.path().to_owned(),
                detail: format!("the store path '{name}': {error}"),
            })
        })
        .collect()
}

impl<T: StoreTransport + Send + Sync> StoreTransport for Recording<T> {
    type Hold = T::Hold;

    async fn trust(&self) -> Result<Trust, TransportError> {
        self.store.trust().await
    }

    async fn open(&self) -> Result<(), TransportError> {
        self.store.open().await
    }

    async fn options(&self) -> Result<ClientOptions, TransportError> {
        self.store.options().await
    }

    fn local(&self) -> bool {
        self.store.local()
    }

    fn operations(&self) -> Option<NonZeroUsize> {
        self.store.operations()
    }

    fn local_roots(&self) -> Option<LocalRoots> {
        self.store.local_roots()
    }

    /// a derivation's outputs get their rows here too, in the same commit. the daemon registers
    /// them as it builds, with no call of Shikumi's between.
    async fn add_derivations(
        &self,
        derivations: &[&StoreDerivation],
    ) -> Result<Vec<StorePath>, TransportError> {
        let paths: BTreeSet<StorePath> = derivations
            .iter()
            .flat_map(|drv| std::iter::once(drv.path()).chain(drv.outputs().values()))
            .cloned()
            .collect();
        self.record(paths.into_iter().collect()).await?;
        self.store.add_derivations(derivations).await
    }

    async fn add_sources(&self, sources: Vec<SourceNar>) -> Result<(), TransportError> {
        let paths = sources
            .iter()
            .map(|source| source.address.path().clone())
            .collect();
        self.record(paths).await?;
        self.store.add_sources(sources).await
    }

    async fn build(
        &self,
        targets: &[BuildTarget],
        told: Option<Told>,
    ) -> Result<Vec<BTreeMap<OutputName, StorePath>>, TransportError> {
        self.store.build(targets, told).await
    }

    async fn check(&self, targets: &[BuildTarget]) -> Result<Vec<bool>, TransportError> {
        self.store.check(targets).await
    }

    async fn hold(
        &self,
        hold: &Self::Hold,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        let valid = self.store.hold(hold, paths).await?;
        let mut known = self.known();
        for path in paths.iter().filter(|path| !valid.contains(*path)) {
            known.entry(path.clone()).or_insert(Known::Lacking);
        }
        drop(known);
        Ok(valid)
    }

    async fn query_valid(
        &self,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        self.store.query_valid(paths).await
    }

    async fn query_path_info(&self, paths: &[StorePath]) -> Result<Vec<PathInfo>, TransportError> {
        self.store.query_path_info(paths).await
    }

    fn read_nar(&self, info: &PathInfo) -> NarReader {
        self.store.read_nar(info)
    }

    async fn add_roots(&self, roots: &[GcRoot]) -> Result<(), TransportError> {
        self.store.add_roots(roots).await
    }
}
