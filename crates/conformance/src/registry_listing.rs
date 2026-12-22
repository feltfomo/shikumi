//! a registry crate's source as the owned sandbox shows its build script and the compile that
//! loads its proc macro. there the source is a unit's unpack, made in the memory root, whose
//! memory filesystem lists a directory newest first. a derivation's build lists the store path
//! instead, which the daemon made in its NAR's order.
//!
//! two crates of the case's own stand in for a registry. `listed`'s build script and its macro call
//! each name the entries of its directory in the order the directory gives, and `lister` is the
//! macro. each is packed with its entries in an order that is neither its names' nor their reverse.
//! it's put where Shikumi's download of it would go, in the store for the derivation build and in
//! the cache for the owned one, and given to Cargo as a directory source. the case runs in the
//! memory child, which mounts the memory filesystem.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::{FixedHash, Ingestion, Sha256, StorePath};
use shikumi_engine::{Choice, Config, Engine, Plan, WorkPlace};
use shikumi_rust::Toolchain;
use shikumi_state::Database;
use shikumi_testing::MEMORY;
use shikumi_trace::Trace;
use shikumi_transport::StoreTransport;

use crate::HarnessError;
use crate::engine::{Context, Said, engine_error};
use crate::rust::io;

const CASE: &str = "registry-listing";

/// the slots the owned build runs with, so the two crates' units can run beside each other.
const SLOTS: NonZeroUsize = NonZeroUsize::new(4).expect("four isn't zero");

/// one stand-in registry crate: its name, at version 0.1.0, and its files in the order its
/// `.crate` holds them.
struct Packed {
    name: &'static str,
    files: &'static [(&'static str, &'static str)],
}

/// the macro, a dependency of `listed`.
const LISTER: Packed = Packed {
    name: "lister",
    files: &[
        (
            "Cargo.toml",
            "[package]\nname = \"lister\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nproc-macro = true\n",
        ),
        ("src/lib.rs", crate::rust::LISTER),
    ],
};

/// the crate that lists itself. its top-level entries are made `src`, `Cargo.toml`, `build.rs`,
/// `zeta.txt`, `alpha.txt`. a memory filesystem lists them in the reverse of that. no store path
/// lists them that way, whether its filesystem gives names in order, as btrfs does, or
/// newest first, as a store on a memory filesystem does after the daemon made them by name.
const LISTED: Packed = Packed {
    name: "listed",
    files: &[
        (
            "src/lib.rs",
            "include!(concat!(env!(\"OUT_DIR\"), \"/listed.rs\"));\nlister::listing!();\n",
        ),
        (
            "Cargo.toml",
            "[package]\nname = \"listed\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nlister = \"0.1.0\"\n",
        ),
        ("build.rs", BUILD_SCRIPT),
        ("zeta.txt", "packed before alpha.txt\n"),
        ("alpha.txt", "packed last\n"),
    ],
};

/// `listed`'s build script. it writes a constant naming its package's entries, in the order the
/// directory gives.
const BUILD_SCRIPT: &str = r#"fn main() {
    let names: Vec<String> = std::fs::read_dir(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(
        format!("{out}/listed.rs"),
        format!("pub const LISTED_BY_SCRIPT: &str = {:?};\n", names.join(" ")),
    )
    .unwrap();
    println!("cargo::rerun-if-changed=build.rs");
}
"#;

/// the case, under `toolchain`, in `work`. the workspace built in the owned sandbox, its work in
/// the memory root, and as derivations, each from an empty start, has to give the same bytes for
/// every unit.
pub(crate) async fn run<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    toolchain: &Toolchain,
    work: &Path,
) -> Result<(), HarnessError> {
    let tag = toolchain.rustc.store_name().as_str().to_owned();
    let case = work.join(format!("{CASE}-{tag}"));
    let (packing, vendor, root) = (case.join("packing"), case.join("vendor"), case.join("ws"));
    let (mut files, mut downloads) = (Vec::new(), Vec::new());
    for packed in [&LISTER, &LISTED] {
        let (file, download) = pack(toolchain, context, packed, (&packing, &vendor, &case)).await?;
        files.push(file);
        downloads.push(download);
    }
    let added = add_fixed(&files).await?;
    if added != downloads {
        return Err(engine_error(format!(
            "{CASE}: the store added the `.crate` files as {added:?}, where Shikumi's downloads \
             of them are {downloads:?}"
        )));
    }
    // nothing roots the `.crate` files, so the case holds them until both builds are done.
    let hold = T::Hold::default();
    let held = store.hold(&hold, &added).await?;
    if held.len() != added.len() {
        return Err(engine_error(format!(
            "{CASE}: the store holds {} of the {} `.crate` files just added",
            held.len(),
            added.len()
        )));
    }
    crate::rust::write_files(
        &root,
        vec![
            (
                "Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nlisted = \"0.1.0\"\n"
                    .to_owned(),
            ),
            (
                "src/lib.rs",
                format!(
                    "// {}\npub const LISTED: [&str; 2] = [listed::LISTED_BY_SCRIPT, listed::LISTED_BY_MACRO];\n",
                    context.salt.as_str()
                ),
            ),
            (
                ".cargo/config.toml",
                format!(
                    "[source.crates-io]\nreplace-with = \"vendored\"\n\n[source.vendored]\ndirectory = \"{}\"\n",
                    vendor.display()
                ),
            ),
        ],
    )
    .await?;
    crate::rust::lock(toolchain, &root).await?;
    let plan = crate::rust::plan(context, toolchain, &root).await?;
    let brought = downloads.into_iter().zip(files).collect();
    crate::rust::bring(&case.join("owned"), brought).await?;
    let owned = owned_engine(&store, &case.join("owned"), &tag).await?;
    let sandboxed = owned
        .build(
            plan.clone(),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    Said::checked(
        CASE,
        &format!("{tag}: where the owned build worked"),
        "in memory",
        if sandboxed.filled || sandboxed.drained.is_some() {
            "on disk for some of its runs"
        } else {
            "in memory"
        },
    );
    drop(owned);
    let derivations =
        crate::rust::rust_engine(&store, &case.join("derivations"), Choice::Derivations, None)
            .await?;
    let built = derivations
        .build(
            plan.clone(),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .map_err(engine_error)?;
    for (unit, (from_derivation, from_owned)) in plan
        .units()
        .iter()
        .zip(built.units.iter().zip(&sandboxed.units))
    {
        Said::checked(
            CASE,
            &format!(
                "{tag}: {}'s output from both executors, each from an empty start",
                unit.name
            ),
            context.dir.display(&from_derivation.output),
            context.dir.display(&from_owned.output),
        );
    }
    drop(hold);
    Ok(())
}

/// packs `packed` as its `.crate` in `case`, its entries in the order it gives them, and lays it
/// out in `vendor` as Cargo's directory source has it, under the checksum the `.crate` has.
/// returns the `.crate`'s path, and the store path Shikumi's download of it names.
async fn pack(
    toolchain: &Toolchain,
    context: &Context<'_>,
    packed: &Packed,
    (packing, vendor, case): (&Path, &Path, &Path),
) -> Result<(PathBuf, StorePath), HarnessError> {
    let top = format!("{}-0.1.0", packed.name);
    let files: Vec<(String, String)> = packed
        .files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect();
    let (packing, vendor) = (packing.join(&top), vendor.join(&top));
    shikumi_parallel::blocking({
        let (files, packing, vendor) = (files.clone(), packing.clone(), vendor.clone());
        move || {
            for (path, text) in &files {
                for dir in [&packing, &vendor] {
                    let target = dir.join(path);
                    let parent = target.parent().expect("a file is in a directory");
                    std::fs::create_dir_all(parent).map_err(io(parent))?;
                    std::fs::write(&target, text).map_err(io(&target))?;
                }
            }
            Ok::<_, HarnessError>(())
        }
    })
    .await?;
    let file = case.join(format!("{top}.crate"));
    let tar = PathBuf::from(context.dir.display(&toolchain.tar)).join("bin/tar");
    let mut packing_it = std::process::Command::new(&tar);
    packing_it
        .args([
            "--create",
            "--gzip",
            "--owner=0",
            "--group=0",
            "--numeric-owner",
        ])
        .arg("--file")
        .arg(&file)
        .arg("--directory")
        .arg(
            packing
                .parent()
                .expect("a package is in the packing directory"),
        )
        .args(files.iter().map(|(path, _)| format!("{top}/{path}")))
        .env(
            "PATH",
            PathBuf::from(context.dir.display(&toolchain.gzip)).join("bin"),
        );
    let status = shikumi_parallel::process::status(packing_it)
        .await
        .map_err(io(&tar))?;
    if !status.success() {
        return Err(engine_error(format!(
            "{CASE}: packing {top} ended with {status}"
        )));
    }
    let checksum = shikumi_parallel::blocking({
        let (file, vendor) = (file.clone(), vendor.clone());
        move || {
            let bytes = std::fs::read(&file).map_err(io(&file))?;
            let checksum = Sha256::digest(&bytes);
            let recorded = vendor.join(".cargo-checksum.json");
            std::fs::write(
                &recorded,
                format!("{{\"files\":{{}},\"package\":\"{}\"}}", checksum.to_hex()),
            )
            .map_err(io(&recorded))?;
            Ok::<_, HarnessError>(checksum)
        }
    })
    .await?;
    let expected = context.dir.fixed_output_path(
        &format!("{top}.crate"),
        &FixedHash {
            ingestion: Ingestion::Flat,
            sha256: checksum,
        },
    );
    Ok((file, expected))
}

/// adds each of `files` to the store by its flat SHA-256 under its own name, the path a
/// fixed-output download of the same bytes and name has, so the daemon never builds the download.
/// returns the paths, in `files`' order.
async fn add_fixed(files: &[PathBuf]) -> Result<Vec<StorePath>, HarnessError> {
    let mut adding = std::process::Command::new("nix-store");
    adding.args(["--add-fixed", "sha256"]).args(files);
    let output = shikumi_parallel::process::output(adding)
        .await
        .map_err(|source| HarnessError::Usage(format!("can't run nix-store: {source}")))?;
    if !output.status.success() {
        return Err(HarnessError::Usage(format!(
            "nix-store --add-fixed failed: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
        )));
    }
    let dir = shikumi_derivation::StoreDir::default();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| dir.parse(line.trim()).map_err(HarnessError::from))
        .collect()
}

/// an engine on the owned sandbox whose run directories and front tier are in the memory root,
/// with its state, cache and the disk fallbacks under `dir`.
async fn owned_engine<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    dir: &Path,
    tag: &str,
) -> Result<Engine<T>, HarnessError> {
    shikumi_parallel::blocking({
        let dir = dir.to_owned();
        move || std::fs::create_dir_all(&dir).map_err(io(&dir))
    })
    .await?;
    let database =
        Database::open(&dir.join("state.sqlite"))?.with_boot(shikumi_state::Boot::host());
    let memory = Path::new(MEMORY).join(format!("{CASE}-{tag}"));
    let (engine, _) = Engine::new(
        store.clone(),
        database,
        Config {
            dir: shikumi_derivation::StoreDir::default(),
            work_dir: WorkPlace {
                dir: memory.join("work"),
                disk: Some(dir.join("work")),
            },
            slots: SLOTS,
            choice: Choice::Edit,
            cache: shikumi_engine::Cache {
                dir: shikumi_cache::CacheDir::new(dir.join("cache")),
                handed: WorkPlace {
                    dir: memory.join("handed"),
                    disk: Some(dir.join("handed")),
                },
                locks: shikumi_state::locks::Locks::at(&dir.join("locks")),
                fetching: shikumi_engine::Fetching::on_disk(dir.join("fetches")),
            },
            sessions: None,
            machine: None,
            cores: NonZeroUsize::new(4).expect("four isn't zero"),
        },
    )
    .await
    .map_err(engine_error)?;
    Ok(engine)
}
