//! a local file binary cache: one uncompressed NAR per path under `nar/`, and one `.narinfo` per
//! path naming it. the CLI transport adds sources through a throwaway one, and the push path
//! uploads to one, so both write the format here.
//!
//! a reader finds a path by its `.narinfo`, so each entry's NAR is written first and its
//! `.narinfo` last, each by a rename, and an entry's `.narinfo` waits for the ones of its
//! references in the batch. a cache being written is always one a reader can use: what it lists
//! is complete, closure included.
//!
//! no CLI command adds a NAR with references: `nix store add` and `nix-store --add` take none. a
//! `.narinfo` carries them, with a `CA` field for a content-addressed path, and the daemon accepts
//! a path from an untrusted client only when that content address reproduces the path
//! (`ValidPathInfo::isContentAddressed` in CppNix 2.35.3 `src/libstore/path-info.cc`, checked from
//! `wopAddToStoreNar` in `src/libstore/daemon.cc`). so the daemon re-derives every source the CLI
//! transport sends this way.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use shikumi_derivation::{ContentAddress, StoreDir, StorePath};
use tokio::io::AsyncWriteExt;

use crate::jobs::run_graph;
use crate::{NarReader, PathInfo, TransportError};

/// one path to put in a cache: what the store records for it, its content address if it has one,
/// and a reader of its NAR, which must yield exactly `info.nar_size` bytes.
pub struct CacheEntry {
    pub info: PathInfo,
    pub content_address: Option<ContentAddress>,
    pub nar: NarReader,
}

impl std::fmt::Debug for CacheEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheEntry")
            .field("info", &self.info)
            .field("content_address", &self.content_address)
            .finish_non_exhaustive()
    }
}

/// whether a cache's NARs reach the disk before their `.narinfo` lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// each NAR is synced before it's listed, so a crash never leaves a listed path whose NAR is
    /// incomplete. a cache anything substitutes from later needs this.
    Synced,
    /// each NAR is flushed to its file but not synced: for a cache this process reads once and
    /// deletes, where a crash loses the whole cache anyway.
    Flushed,
}

/// a binary cache in a local directory, for the store at `dir`.
#[derive(Debug, Clone)]
pub struct FileCache {
    root: PathBuf,
    dir: StoreDir,
    durability: Durability,
}

impl FileCache {
    /// opens the cache at `root`, making it if it isn't one yet. an existing cache for another
    /// store directory is refused, since every path in it would name the wrong store.
    pub async fn open(
        root: &Path,
        dir: &StoreDir,
        durability: Durability,
    ) -> Result<Self, TransportError> {
        let nar_dir = root.join("nar");
        tokio::fs::create_dir_all(&nar_dir)
            .await
            .map_err(TransportError::io(&nar_dir))?;
        let info = root.join("nix-cache-info");
        let wanted = format!("StoreDir: {}\n", dir.as_str());
        match tokio::fs::read_to_string(&info).await {
            Ok(found) if found == wanted => {}
            Ok(found) => {
                return Err(TransportError::Unsupported(format!(
                    "{} is a binary cache for another store: {}",
                    root.display(),
                    found.trim_end()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                publish(&info, wanted.as_bytes()).await?;
            }
            Err(error) => return Err(TransportError::io(&info)(error)),
        }
        Ok(Self {
            root: root.to_owned(),
            dir: dir.clone(),
            durability,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// the URL `nix copy` and substituters take for this cache.
    pub fn url(&self) -> String {
        format!("file://{}", self.root.display())
    }

    /// the subset of `paths` the cache already lists, from one blocking task for the batch.
    pub async fn listed(
        &self,
        paths: Vec<StorePath>,
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut listed = BTreeSet::new();
            for path in paths {
                let narinfo = cache.narinfo_path(&path);
                if narinfo.try_exists().map_err(TransportError::io(&narinfo))? {
                    listed.insert(path);
                }
            }
            Ok(listed)
        })
        .await
        .expect("checking files doesn't panic")
    }

    /// writes every entry, at most `limit` NARs at once, and returns the NAR bytes written. an
    /// entry's `.narinfo` appears only after its NAR and after the `.narinfo` of every reference
    /// in the batch; references outside the batch are the caller's to have put there first.
    pub async fn put(&self, entries: Vec<CacheEntry>, limit: usize) -> Result<u64, TransportError> {
        let index: HashMap<StorePath, usize> = entries
            .iter()
            .enumerate()
            .map(|(i, entry)| (entry.info.path.clone(), i))
            .collect();
        let waits_for: Vec<Vec<usize>> = entries
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                entry
                    .info
                    .references
                    .iter()
                    .filter_map(|reference| index.get(reference).copied())
                    .filter(|&j| j != i)
                    .collect()
            })
            .collect();
        let written = Arc::new(AtomicU64::new(0));
        let mut entries: Vec<Option<CacheEntry>> = entries.into_iter().map(Some).collect();
        run_graph(limit, &waits_for, |i| {
            let entry = entries[i]
                .take()
                .expect("the scheduler starts each entry once");
            let cache = self.clone();
            let written = written.clone();
            async move {
                let size = cache.put_one(entry).await?;
                written.fetch_add(size, Ordering::Relaxed);
                Ok(())
            }
        })
        .await?;
        Ok(written.load(Ordering::Relaxed))
    }

    async fn put_one(&self, entry: CacheEntry) -> Result<u64, TransportError> {
        let CacheEntry {
            info,
            content_address,
            mut nar,
        } = entry;
        // one file per path, named by its hash part, so entries never collide.
        let nar_name = format!("{}.nar", info.path.hash_part());
        let nar_path = self.root.join("nar").join(&nar_name);
        let partial = crate::links::temporary(&nar_path);
        let mut file = tokio::fs::File::create(&partial)
            .await
            .map_err(TransportError::io(&partial))?;
        let copied = tokio::io::copy(&mut nar, &mut file).await;
        let size = match copied {
            Ok(size) if size == info.nar_size => size,
            Ok(size) => {
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(TransportError::Nar {
                    path: self.dir.display(&info.path),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("is {size} bytes, not its declared {}", info.nar_size),
                    ),
                });
            }
            Err(source) => {
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(TransportError::Nar {
                    path: self.dir.display(&info.path),
                    source,
                });
            }
        };
        // tokio's file finishes its last write in the background; a reader must see all of it.
        file.flush().await.map_err(TransportError::io(&partial))?;
        if self.durability == Durability::Synced {
            file.sync_all()
                .await
                .map_err(TransportError::io(&partial))?;
        }
        drop(file);
        tokio::fs::rename(&partial, &nar_path)
            .await
            .map_err(TransportError::io(&nar_path))?;
        let text = narinfo(&self.dir, &info, content_address.as_ref(), &nar_name);
        publish(&self.narinfo_path(&info.path), text.as_bytes()).await?;
        Ok(size)
    }

    fn narinfo_path(&self, path: &StorePath) -> PathBuf {
        self.root.join(format!("{}.narinfo", path.hash_part()))
    }
}

/// the `.narinfo` for a NAR stored uncompressed, so the file's hash and size are the NAR's.
fn narinfo(
    dir: &StoreDir,
    info: &PathInfo,
    content_address: Option<&ContentAddress>,
    nar_name: &str,
) -> String {
    let base32 = info.nar_hash.to_base32();
    let mut text = String::new();
    writeln!(text, "StorePath: {}", dir.display(&info.path)).unwrap();
    writeln!(text, "URL: nar/{nar_name}").unwrap();
    writeln!(text, "Compression: none").unwrap();
    writeln!(text, "FileHash: sha256:{base32}").unwrap();
    writeln!(text, "FileSize: {}", info.nar_size).unwrap();
    writeln!(text, "NarHash: sha256:{base32}").unwrap();
    writeln!(text, "NarSize: {}", info.nar_size).unwrap();
    if !info.references.is_empty() {
        text.push_str("References:");
        for reference in &info.references {
            text.push(' ');
            text.push_str(reference.base_name());
        }
        text.push('\n');
    }
    if let Some(deriver) = &info.deriver {
        writeln!(text, "Deriver: {}", deriver.base_name()).unwrap();
    }
    if let Some(content_address) = content_address {
        writeln!(text, "CA: {content_address}").unwrap();
    }
    text
}

/// writes a small file whole and renames it into place, so a reader sees all of it or nothing.
async fn publish(path: &Path, bytes: &[u8]) -> Result<(), TransportError> {
    let partial = crate::links::temporary(path);
    tokio::fs::write(&partial, bytes)
        .await
        .map_err(TransportError::io(&partial))?;
    tokio::fs::rename(&partial, path)
        .await
        .map_err(TransportError::io(path))
}

#[cfg(test)]
mod tests {
    use shikumi_derivation::{NarNode, References, Sha256, StoreName};

    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn a_narinfo_carries_references_the_content_address_and_the_streamed_size() {
        let dir = StoreDir::default();
        let nar = NarNode::regular(false, b"a".to_vec()).to_nar().unwrap();
        let base = dir
            .source_address(
                &StoreName::new("a").unwrap(),
                nar.hash,
                References::default(),
            )
            .unwrap();
        let referring = dir
            .source_address(
                &StoreName::new("b").unwrap(),
                nar.hash,
                References::new([base.path().clone()].into()),
            )
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let entries = [&base, &referring]
            .into_iter()
            .map(|address| CacheEntry {
                info: PathInfo {
                    path: address.path().clone(),
                    nar_hash: nar.hash,
                    nar_size: nar.bytes.len() as u64,
                    references: address.references().clone(),
                    deriver: None,
                },
                content_address: Some(address.content_address()),
                nar: Box::new(std::io::Cursor::new(nar.bytes.clone())),
            })
            .collect();
        let written = runtime()
            .block_on(async {
                FileCache::open(root.path(), &dir, Durability::Synced)
                    .await?
                    .put(entries, 2)
                    .await
            })
            .unwrap();
        assert_eq!(written, 2 * nar.bytes.len() as u64);
        let info = std::fs::read_to_string(
            root.path()
                .join(format!("{}.narinfo", referring.path().hash_part())),
        )
        .unwrap();
        let base32 = nar.hash.to_base32();
        assert!(info.contains(&format!("References: {}\n", base.path().base_name())));
        assert!(info.contains(&format!("CA: fixed:r:sha256:{base32}\n")));
        assert!(info.contains(&format!("NarSize: {}\n", nar.bytes.len())));
        let stored = std::fs::read(
            root.path()
                .join("nar")
                .join(format!("{}.nar", referring.path().hash_part())),
        )
        .unwrap();
        assert_eq!(stored, nar.bytes);
        let left: Vec<_> = std::fs::read_dir(root.path().join("nar"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 2, "a temporary was left behind: {left:?}");
    }

    // a NAR shorter than its declared size would make a cache entry no reader can use, so it's
    // refused before its `.narinfo` exists.
    #[test]
    fn a_short_nar_lists_nothing() {
        let dir = StoreDir::default();
        let root = tempfile::tempdir().unwrap();
        let path = StorePath::from_base_name("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-a").unwrap();
        let error = runtime()
            .block_on(async {
                let cache = FileCache::open(root.path(), &dir, Durability::Synced).await?;
                cache
                    .put(
                        vec![CacheEntry {
                            info: PathInfo {
                                path: path.clone(),
                                nar_hash: Sha256::digest(b"x"),
                                nar_size: 10,
                                references: BTreeSet::new(),
                                deriver: None,
                            },
                            content_address: None,
                            nar: Box::new(std::io::Cursor::new(b"x".to_vec())),
                        }],
                        1,
                    )
                    .await?;
                Ok::<_, TransportError>(())
            })
            .unwrap_err();
        assert!(matches!(error, TransportError::Nar { .. }), "{error}");
        let listed = runtime()
            .block_on(async {
                FileCache::open(root.path(), &dir, Durability::Synced)
                    .await?
                    .listed(vec![path.clone()])
                    .await
            })
            .unwrap();
        assert!(listed.is_empty());
    }

    #[test]
    fn a_cache_for_another_store_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let error = runtime()
            .block_on(async {
                FileCache::open(root.path(), &StoreDir::default(), Durability::Synced).await?;
                FileCache::open(
                    root.path(),
                    &StoreDir::new("/other/store").unwrap(),
                    Durability::Synced,
                )
                .await
            })
            .unwrap_err();
        assert!(matches!(error, TransportError::Unsupported(_)), "{error}");
    }
}
