//! each package's source in the store. a registry crate is a fixed-output derivation that
//! downloads its `.crate` by the checksum `Cargo.lock` holds, unpacked later by a unit of the
//! plan. every other package, the workspace's own, a path dependency or a git one Cargo has
//! checked out, is read from disk and added by content, so two checkouts of the same files give
//! the same path whatever directory they're in.
//!
//! a package's files are its directory's, less `target`, hidden entries and nested packages, plus
//! any file outside it that one of its sources names in `include_str!`, `include_bytes!` or
//! `include!` with a literal path, at the same place relative to it. a unit sees only its declared
//! inputs, so a file the scan misses fails the compile that reads it, naming the file.
//!
//! a package inside the workspace is laid out from the workspace's root, holding only its own
//! files at their places there, so a path a crate builds from `CARGO_MANIFEST_DIR`, such as a
//! test's `../..`, lands where it does in the checkout rather than above the store path.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use shikumi_derivation::{
    Derivation, FixedHash, Ingestion, Nar, NarNode, Outputs, References, Sha256, SourceAddress,
    StoreDir, StoreName, StorePath,
};
use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::{Step, Trace, monotonic_ns};
use shikumi_transport::{BuildTarget, SourceNar, StoreTransport};

use crate::lock::{Key, Lock};
use crate::metadata::Metadata;
use crate::{RustError, Toolchain};

/// where a package's source is.
#[derive(Debug, Clone)]
pub(crate) enum Source {
    /// added by content: the package's directory is `rel` inside `path`.
    Store { path: StorePath, rel: String },
    /// a registry crate's `.crate` file, which a unit of the plan unpacks.
    Crate { file: StorePath },
}

/// a package read from disk, with the address its files give it.
struct OnDisk {
    id: String,
    address: SourceAddress,
    rel: String,
    package_dir: PathBuf,
    root: Option<PathBuf>,
}

/// how crates.io's crates are recorded in `Cargo.lock`, whatever protocol fetched them (Cargo
/// 0.100.0 `CRATES_IO_INDEX`, `src/sources/registry/mod.rs`).
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// the store a plan's sources go into, the hold that keeps them valid, and the trace that times
/// each step of getting them there.
pub(crate) struct Context<'a, T: StoreTransport> {
    pub(crate) store: &'a T,
    pub(crate) dir: &'a StoreDir,
    pub(crate) hold: &'a T::Hold,
    pub(crate) trace: &'a Trace,
}

/// every package in `wanted`, by id, with its source in the store and held, and the NAR bytes
/// sent to put the ones the store lacked there.
pub(crate) async fn prepare<T: StoreTransport>(
    context: &Context<'_, T>,
    toolchain: &Toolchain,
    metadata: &Metadata,
    wanted: &BTreeSet<&str>,
    lock: &Lock,
) -> Result<(HashMap<String, Source>, u64), RustError> {
    let Context {
        store,
        dir,
        hold,
        trace,
    } = *context;
    let mut fetched = Vec::new();
    let mut on_disk = Vec::new();
    for package in metadata
        .packages
        .iter()
        .filter(|package| wanted.contains(package.id.as_str()))
    {
        match package.source.as_deref() {
            Some(source) if source.starts_with("registry+") => {
                if source != CRATES_IO {
                    return Err(RustError::Workspace(format!(
                        "{} {} comes from the registry {source}, and only crates.io is supported",
                        package.name, package.version
                    )));
                }
                let key = Key {
                    name: package.name.clone(),
                    version: package.version.clone(),
                    source: package.source.clone(),
                };
                let checksum = lock.checksums.get(&key).ok_or_else(|| {
                    RustError::Lock(format!(
                        "{} {} has no checksum",
                        package.name, package.version
                    ))
                })?;
                let drv = download(dir, toolchain, &package.name, &package.version, checksum)?;
                fetched.push((package.id.clone(), drv));
            }
            _ => {
                let package_dir = package
                    .manifest_path
                    .parent()
                    .expect("a manifest is in a directory")
                    .to_owned();
                // a git checkout or a path outside the workspace has no place in it.
                let root = package_dir
                    .starts_with(&metadata.workspace_root)
                    .then(|| metadata.workspace_root.clone());
                on_disk.push((
                    package.id.clone(),
                    format!("{}-{}-source", package.name, package.version),
                    package_dir,
                    root,
                ));
            }
        }
    }
    // each package's address first, keeping no NAR: most are in the store already, and only those
    // that aren't are read again to be sent.
    let addressed: Vec<OnDisk> = {
        let dir = dir.clone();
        trace
            .time_async(
                Step::SourceScan,
                None,
                shikumi_parallel::run(move || {
                    on_disk
                        .into_par_iter()
                        .map(|(id, name, package_dir, root)| {
                            let (rel, nar) = package_nar(&package_dir, root.as_deref())?;
                            let name = StoreName::new(name)
                                .map_err(|e| RustError::Store(e.to_string()))?;
                            let address = dir
                                .source_address(&name, nar.hash, References::default())
                                .map_err(|e| RustError::Store(e.to_string()))?;
                            Ok(OnDisk {
                                id,
                                address,
                                rel,
                                package_dir,
                                root,
                            })
                        })
                        .collect::<Result<Vec<_>, RustError>>()
                }),
            )
            .await?
    };
    let mut sources = HashMap::new();
    // held before anything is added or built, so each stays held whichever connection or
    // process produces it.
    let mut held: Vec<StorePath> = addressed
        .iter()
        .map(|package| package.address.path().clone())
        .collect();
    for (_, drv) in &fetched {
        held.push(drv.path().clone());
        held.push(output(drv).clone());
    }
    let valid = trace
        .time_async(Step::Hold, None, store.hold(hold, &held))
        .await?;
    let (present, absent): (Vec<OnDisk>, Vec<OnDisk>) = addressed
        .into_iter()
        .partition(|package| valid.contains(package.address.path()));
    let added_from = monotonic_ns();
    let read_again = shikumi_parallel::run(move || {
        absent
            .into_par_iter()
            .map(|package| {
                let (_, nar) = package_nar(&package.package_dir, package.root.as_deref())?;
                if nar.hash != *package.address.nar_hash() {
                    return Err(RustError::Workspace(format!(
                        "{} changed while it was being added to the store",
                        package.package_dir.display()
                    )));
                }
                Ok((package, nar))
            })
            .collect::<Result<Vec<_>, RustError>>()
    })
    .await?;
    let mut adds = Vec::with_capacity(read_again.len());
    let mut sent = 0;
    for (package, nar) in read_again {
        sources.insert(
            package.id,
            Source::Store {
                path: package.address.path().clone(),
                rel: package.rel,
            },
        );
        sent += nar.bytes.len() as u64;
        adds.push(SourceNar {
            nar_size: nar.bytes.len() as u64,
            nar: Box::new(std::io::Cursor::new(nar.bytes)),
            address: package.address,
        });
    }
    if !adds.is_empty() {
        store.add_sources(adds).await?;
        trace.record(Step::SourceAdd, None, added_from, monotonic_ns());
    }
    for package in present {
        sources.insert(
            package.id,
            Source::Store {
                path: package.address.path().clone(),
                rel: package.rel,
            },
        );
    }
    let missing: Vec<&shikumi_derivation::StoreDerivation> = fetched
        .iter()
        .filter(|(_, drv)| !valid.contains(output(drv)))
        .map(|(_, drv)| drv)
        .collect();
    if !missing.is_empty() {
        trace
            .time_async(Step::DrvWrite, None, store.add_derivations(&missing))
            .await?;
        let targets: Vec<BuildTarget> = missing
            .iter()
            .map(|drv| BuildTarget {
                derivation: drv.path().clone(),
                outputs: BTreeSet::from([shikumi_action::output().clone()]),
            })
            .collect();
        trace
            .time_async(Step::Build, None, store.build(&targets))
            .await?;
    }
    for (id, drv) in fetched {
        sources.insert(
            id,
            Source::Crate {
                file: output(&drv).clone(),
            },
        );
    }
    Ok((sources, sent))
}

fn output(drv: &shikumi_derivation::StoreDerivation) -> &StorePath {
    drv.output(shikumi_action::OUTPUT)
        .expect("a download has its one output")
}

/// the fixed-output derivation that downloads a crates.io crate, checked against its checksum.
fn download(
    dir: &StoreDir,
    toolchain: &Toolchain,
    name: &str,
    version: &str,
    checksum: &str,
) -> Result<shikumi_derivation::StoreDerivation, RustError> {
    let sha256 = Sha256::parse_hex(checksum)
        .map_err(|e| RustError::Lock(format!("{name} {version}'s checksum: {e}")))?;
    let store_name = StoreName::new(format!("{name}-{version}.crate"))
        .map_err(|e| RustError::Store(e.to_string()))?;
    let mut drv = Derivation::new(
        store_name,
        Outputs::Fixed(FixedHash {
            ingestion: Ingestion::Flat,
            sha256,
        }),
        toolchain.system.clone(),
        format!("{}/bin/curl", dir.display(&toolchain.curl)),
    );
    let placeholder = shikumi_action::output().placeholder();
    for arg in [
        "--fail",
        "--location",
        "--silent",
        "--show-error",
        "--retry",
        "3",
        "--cacert",
        &format!(
            "{}/etc/ssl/certs/ca-bundle.crt",
            dir.display(&toolchain.cacert)
        ),
        "--output",
        &placeholder,
        // crates.io's download URL (`dl` in its index's config.json, with Cargo 0.100.0's
        // `crate_url` appending the crate and version, `crates/cargo-util/src/registry.rs`).
        &format!("https://static.crates.io/crates/{name}/{version}/download"),
    ] {
        drv.arg(arg);
    }
    drv.input_source(toolchain.curl.clone());
    drv.input_source(toolchain.cacert.clone());
    dir.synthesize(drv)
        .map_err(|e| RustError::Store(format!("{name} {version}'s download: {e}")))
}

/// a package directory's files as a NAR, rooted where `root`, if any, the package and every file
/// it includes from outside it meet, with the package's place inside it.
/// the NAR bytes planning sends to add a workspace package's source the store doesn't have: its
/// files, laid out under the workspace's root as planning adds them.
pub fn source_bytes(package: &Path, workspace_root: &Path) -> Result<u64, RustError> {
    Ok(package_nar(package, Some(workspace_root))?.1.bytes.len() as u64)
}

fn package_nar(package: &Path, root: Option<&Path>) -> Result<(String, Nar), RustError> {
    let mut files = Vec::new();
    list(package, package, &mut files)?;
    // each file read once: its node is what the NAR holds, and a source file's text is scanned for
    // what it includes from outside the package.
    let mut nodes = Vec::with_capacity(files.len());
    let mut extra = BTreeSet::new();
    for file in files {
        let node = node(&file)?;
        if file.extension().is_some_and(|e| e == "rs")
            && let NarNode::Regular { contents, .. } = &node
        {
            for named in included(&String::from_utf8_lossy(contents)) {
                let target =
                    normalize(&file.parent().expect("a file is in a directory").join(named));
                if !target.starts_with(package) && target.is_file() {
                    extra.insert(target);
                }
            }
        }
        nodes.push((file, node));
    }
    let mut root = root.unwrap_or(package).to_owned();
    for file in extra.iter().map(PathBuf::as_path).chain([package]) {
        while !file.starts_with(&root) {
            root = root
                .parent()
                .ok_or_else(|| {
                    RustError::Workspace(format!(
                        "{} shares no directory with its package",
                        file.display()
                    ))
                })?
                .to_owned();
        }
    }
    for file in extra {
        let node = node(&file)?;
        nodes.push((file, node));
    }
    let mut tree = BTreeMap::new();
    for (file, node) in nodes {
        let rel = file
            .strip_prefix(&root)
            .expect("every file is under the root");
        insert(&mut tree, rel, node);
    }
    let nar = NarNode::Directory(tree)
        .to_nar()
        .map_err(|e| RustError::Store(e.to_string()))?;
    let rel = package
        .strip_prefix(&root)
        .expect("the package is under the root")
        .to_string_lossy()
        .into_owned();
    Ok((rel, nar))
}

/// the files under `dir` that belong to the package at `package`, in no particular order.
fn list(package: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), RustError> {
    for entry in std::fs::read_dir(dir).map_err(RustError::io(dir))? {
        let entry = entry.map_err(RustError::io(dir))?;
        let name = entry.file_name();
        let path = entry.path();
        if name.to_string_lossy().starts_with('.') || (dir == package && name == "target") {
            continue;
        }
        let kind = entry.file_type().map_err(RustError::io(&path))?;
        if kind.is_dir() {
            // another package nested inside this one is its own source.
            if path.join("Cargo.toml").is_file() {
                continue;
            }
            list(package, &path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

fn node(path: &Path) -> Result<NarNode, RustError> {
    let metadata = std::fs::symlink_metadata(path).map_err(RustError::io(path))?;
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(path).map_err(RustError::io(path))?;
        return Ok(NarNode::Symlink {
            target: target.to_string_lossy().into_owned(),
        });
    }
    use std::os::unix::fs::PermissionsExt;
    let contents = std::fs::read(path).map_err(RustError::io(path))?;
    Ok(NarNode::regular(
        metadata.permissions().mode() & 0o111 != 0,
        contents,
    ))
}

fn insert(tree: &mut BTreeMap<String, NarNode>, rel: &Path, leaf: NarNode) {
    let mut parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let last = parts.pop().expect("a file has a name");
    let mut at = tree;
    for part in parts {
        let entry = at
            .entry(part)
            .or_insert_with(|| NarNode::Directory(BTreeMap::new()));
        let NarNode::Directory(inner) = entry else {
            unreachable!("a directory and a file never share a path on disk");
        };
        at = inner;
    }
    at.insert(last, leaf);
}

/// `path` with `.` and `..` taken out, without touching the disk.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// the literal paths a source file names in `include_str!`, `include_bytes!` and `include!`.
fn included(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    for marker in ["include_str!(", "include_bytes!(", "include!("] {
        let mut rest = text;
        while let Some(at) = rest.find(marker) {
            rest = &rest[at + marker.len()..];
            let argument = rest.trim_start();
            if let Some(quoted) = argument.strip_prefix('"')
                && let Some(end) = quoted.find('"')
                && !quoted[..end].contains('\\')
            {
                found.push(&quoted[..end]);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    // a package can name a file outside its directory, as one that embeds its workspace's schemas
    // does; the source holds that file at the same place relative to the package, so the include
    // resolves inside the store as it does on disk.
    #[test]
    fn a_file_included_from_outside_the_package_is_in_its_source_at_the_same_place() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("tools/app");
        std::fs::create_dir_all(package.join("src")).unwrap();
        std::fs::create_dir_all(root.path().join("schemas")).unwrap();
        std::fs::create_dir_all(package.join("target/debug")).unwrap();
        std::fs::create_dir_all(package.join("nested/src")).unwrap();
        std::fs::write(package.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(
            package.join("src/lib.rs"),
            "pub const S: &str = include_str!(\"../../../schemas/a.json\");\n",
        )
        .unwrap();
        std::fs::write(root.path().join("schemas/a.json"), "{}").unwrap();
        std::fs::write(package.join("target/debug/junk"), "x").unwrap();
        std::fs::write(package.join("nested/Cargo.toml"), "[package]\n").unwrap();
        let (rel, nar) = package_nar(&package, Some(&root.path().join("tools"))).unwrap();
        assert_eq!(rel, "tools/app");
        let expected = NarNode::directory_of([
            ("tools/app/Cargo.toml", b"[package]\n".to_vec()),
            (
                "tools/app/src/lib.rs",
                b"pub const S: &str = include_str!(\"../../../schemas/a.json\");\n".to_vec(),
            ),
            ("schemas/a.json", b"{}".to_vec()),
        ])
        .to_nar()
        .unwrap();
        assert_eq!(
            nar.hash, expected.hash,
            "the source isn't exactly the package and its include"
        );
    }
}
