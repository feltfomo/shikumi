//! a cold row's two sides starting from the same downloads, with nothing extracted, as
//! docs/bench/bar.md says.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use shikumi_derivation::{FixedHash, Ingestion, Sha256, StoreDir, StorePath};
use shikumi_engine::{Choice, Input, Plan};
use shikumi_parallel::rayon::prelude::*;
use shikumi_rust::{Selection, Toolchain};
use shikumi_trace::{Line, Step, Trace};

/// where a Cargo home keeps its downloads, a directory per registry, each file named
/// `<name>-<version>.crate` as crates.io serves it and as Shikumi's download names its output.
const CACHE: &str = "registry/cache";

/// where a Cargo home keeps what it extracted from its downloads.
const SRC: &str = "registry/src";

/// a downloaded crate and the store path its download's output has: a flat sha256 of its bytes
/// under its file's name, a fixed path that depends on nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    pub file: PathBuf,
    pub path: StorePath,
}

/// every `.crate` in `cargo_home`'s registry cache, in path order, with the store path its
/// download's output has, hashed on the pool.
pub fn downloads(cargo_home: &Path, dir: &StoreDir) -> Result<Vec<Download>, String> {
    let cache = cargo_home.join(CACHE);
    let mut files = Vec::new();
    let registries =
        std::fs::read_dir(&cache).map_err(|e| format!("reading {}: {e}", cache.display()))?;
    for registry in registries {
        let registry = registry.map_err(|e| format!("reading {}: {e}", cache.display()))?;
        let entries = std::fs::read_dir(registry.path())
            .map_err(|e| format!("reading {}: {e}", registry.path().display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("reading {}: {e}", cache.display()))?;
            if entry.file_name().to_string_lossy().ends_with(".crate") {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    files
        .into_par_iter()
        .map(|file| {
            let bytes =
                std::fs::read(&file).map_err(|e| format!("reading {}: {e}", file.display()))?;
            let name = file
                .file_name()
                .expect("a listed file has a name")
                .to_string_lossy()
                .into_owned();
            let hash = FixedHash {
                ingestion: Ingestion::Flat,
                sha256: Sha256::digest(&bytes),
            };
            let path = dir.fixed_output_path(&name, &hash);
            Ok(Download { file, path })
        })
        .collect()
}

/// where a build whose `XDG_STATE_HOME` and `XDG_CACHE_HOME` are these looks for its downloads.
#[derive(Debug, Clone)]
pub struct Homes {
    pub state: PathBuf,
    pub cache: PathBuf,
}

impl Homes {
    /// puts `downloads` where the owned sandbox's build finds what it has downloaded.
    fn give(&self, downloads: &[Download]) -> Result<(), String> {
        let state = shikumi_state::StateDir::in_state_home(&self.state);
        let database = shikumi_state::Database::open(&state.database())
            .map_err(|e| format!("opening {}: {e}", state.database().display()))?;
        let cache =
            shikumi_cache::Cache::new(shikumi_cache::CacheDir::in_home(&self.cache), database);
        let files: Vec<(StorePath, PathBuf)> = downloads
            .iter()
            .map(|download| (download.path.clone(), download.file.clone()))
            .collect();
        shikumi_cache::Downloads::on_disk(state.fetches())
            .bring(&cache, &files)
            .map_err(|e| format!("giving Shikumi's cache the downloads: {e}"))
    }
}

/// sets a cold row's start in `cargo_home`: Cargo's extracted sources gone and, for a row of
/// Shikumi's, whose build has `homes`, each download given to it. the owned sandbox reads them from
/// Shikumi's cache, and a derivation from the store, where each it lacks is added flat, at its
/// download's path. Shikumi unpacks its own as units, so neither side starts with the other's
/// extraction. returns the store paths it added, which the run frees with its own. one the store
/// had already isn't the run's.
pub async fn start_cold(cargo_home: &Path, homes: Option<Homes>) -> Result<Vec<String>, String> {
    let home = cargo_home.to_owned();
    shikumi_parallel::blocking(move || {
        let src = home.join(SRC);
        if src.exists() {
            shikumi_tree::remove_tree(&src)
                .map_err(|e| format!("removing {}: {e}", src.display()))?;
        }
        let Some(homes) = homes else {
            return Ok(Vec::new());
        };
        let dir = StoreDir::default();
        let downloads = downloads(&home, &dir)?;
        homes.give(&downloads)?;
        let missing = missing(&downloads, &dir)?;
        if missing.is_empty() {
            return Ok(Vec::new());
        }
        let added = std::process::Command::new("nix-store")
            .args(["--add-fixed", "sha256"])
            .args(missing.iter().map(|download| &download.file))
            .output()
            .map_err(|e| format!("running nix-store --add-fixed: {e}"))?;
        if !added.status.success() {
            return Err(format!(
                "nix-store --add-fixed failed: {}",
                String::from_utf8_lossy(&added.stderr).trim()
            ));
        }
        let printed: Vec<String> = String::from_utf8_lossy(&added.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        let named: Vec<String> = missing
            .iter()
            .map(|download| dir.display(&download.path))
            .collect();
        if printed != named {
            return Err(format!(
                "nix-store --add-fixed added {printed:?}, not the downloads' paths {named:?}"
            ));
        }
        Ok(named)
    })
    .await
}

/// the downloads whose paths the store doesn't have.
fn missing(downloads: &[Download], dir: &StoreDir) -> Result<Vec<Download>, String> {
    let invalid = invalid(downloads.iter().map(|download| &download.path), dir)?;
    Ok(downloads
        .iter()
        .filter(|download| invalid.contains(&download.path))
        .cloned()
        .collect())
}

/// which of `paths` the store doesn't hold as valid.
fn invalid<'a>(
    paths: impl ExactSizeIterator<Item = &'a StorePath>,
    dir: &StoreDir,
) -> Result<HashSet<StorePath>, String> {
    if paths.len() == 0 {
        return Ok(HashSet::new());
    }
    let checked = std::process::Command::new("nix-store")
        .args(["--check-validity", "--print-invalid"])
        .args(paths.map(|path| dir.display(path)))
        .output()
        .map_err(|e| format!("running nix-store --check-validity: {e}"))?;
    if !checked.status.success() {
        return Err(format!(
            "nix-store --check-validity failed: {}",
            String::from_utf8_lossy(&checked.stderr).trim()
        ));
    }
    String::from_utf8_lossy(&checked.stdout)
        .lines()
        .map(|line| {
            dir.parse(line)
                .map_err(|e| format!("nix-store printed {line}, not a store path: {e}"))
        })
        .collect()
}

/// the member sources a plan of the workspace at `manifest` names: what its build adds before
/// any unit runs when the store lacks them, and holds instead when it has them. `plan` reads and
/// writes nothing of the store, so this leaves a cold start cold. it writes its caches beside the
/// workspace, so the workspace is a copy the caller throws away. the selection decides which
/// packages are planned. the executor decides only whether their trees are kept, which no address
/// reads.
pub fn member_sources(
    manifest: &Path,
    toolchain: &Path,
    selection: Selection,
) -> Result<Vec<StorePath>, String> {
    let dir = StoreDir::default();
    let toolchain = Toolchain::from_links(toolchain, &dir).map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting a runtime: {e}"))?;
    // planned from the workspace, as `shikumi build` is run from it.
    let caller = shikumi_rust::Caller::current()
        .map_err(|e| e.to_string())?
        .at(manifest.parent().unwrap_or(Path::new("/")));
    let plan = runtime
        .block_on(shikumi_rust::plan(
            &dir,
            &toolchain,
            manifest,
            selection,
            Choice::Edit,
            &caller,
            (&Trace::start(), &shikumi_rust::Machine::here().boot),
        ))
        .map_err(|e| format!("planning {}: {e}", manifest.display()))?;
    Ok(plan
        .inputs()
        .iter()
        .filter_map(|input| match input {
            Input::Added { address, .. } => Some(address.path().clone()),
            Input::Fetched(_) => None,
        })
        .collect())
}

/// refuses a cold row's start when the store already holds any of the row's member `sources`
/// as valid: its build would hold them rather than add them, and take no source-add step, so
/// the row wouldn't be cold. `invalid` is which of them the store lacks.
pub fn refuse_held(
    sources: &[StorePath],
    invalid: &HashSet<StorePath>,
    dir: &StoreDir,
) -> Result<(), String> {
    let held: Vec<String> = sources
        .iter()
        .filter(|path| !invalid.contains(*path))
        .map(|path| dir.display(path))
        .collect();
    if held.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the cold row can't start cold: the store already holds {} of its member sources, \
             which its build would hold rather than add: {}",
            held.len(),
            held.join(", ")
        ))
    }
}

/// [`refuse_held`] against the store: which of `sources` it lacks, asked of it.
pub fn refuse_held_in_store(sources: &[StorePath]) -> Result<(), String> {
    let dir = StoreDir::default();
    let invalid = invalid(sources.iter(), &dir)?;
    refuse_held(sources, &invalid, &dir)
}

/// whether a build's trace `lines` fetched anything, so a Shikumi cold row that did is refused
/// rather than counted. a fetch's build step serves the whole build. a unit's derivation build
/// names its unit.
pub fn fetched(lines: &[Line]) -> bool {
    lines.iter().any(|line| {
        matches!(line, Line::Span(span) if span.step() == Step::Build && span.unit().is_none())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // a download's path is the flat fixed path of its bytes under its file's name, the one Nix
    // and Shikumi's download derivation both give: this crate's, as a jj build's trace named it
    // and as `nix-store --print-fixed-path sha256 <hash> ahash-0.8.12.crate` prints it. changing
    // it means the bench gives Shikumi downloads at paths its plan never asks for.
    #[test]
    fn a_download_s_path_is_its_flat_fixed_path() {
        let path = StoreDir::default().fixed_output_path(
            "ahash-0.8.12.crate",
            &FixedHash {
                ingestion: Ingestion::Flat,
                sha256: Sha256::parse_hex(
                    "5a15f179cd60c4584b8a8c596927aadc462e27f2ca70c04e0071964a73ba7a75",
                )
                .unwrap(),
            },
        );
        assert_eq!(
            StoreDir::default().display(&path),
            "/nix/store/303g03yzxkfh4kiy8p2hb3r0ybcaawjj-ahash-0.8.12.crate"
        );
    }

    // a planted Cargo home's downloads come back with the paths their bytes and names give, in
    // path order, whichever registry directory each is in.
    #[test]
    fn a_cargo_home_s_downloads_come_back_with_their_paths() {
        let home = tempfile::tempdir().unwrap();
        let registry = home.path().join(CACHE).join("index.crates.io-0");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(registry.join("b-0.1.0.crate"), b"b").unwrap();
        std::fs::write(registry.join("a-0.1.0.crate"), b"a").unwrap();
        std::fs::write(registry.join(".package-cache"), b"").unwrap();
        let dir = StoreDir::default();
        let found = downloads(home.path(), &dir).unwrap();
        let flat = |bytes: &[u8]| FixedHash {
            ingestion: Ingestion::Flat,
            sha256: Sha256::digest(bytes),
        };
        assert_eq!(
            found,
            [
                Download {
                    file: registry.join("a-0.1.0.crate"),
                    path: dir.fixed_output_path("a-0.1.0.crate", &flat(b"a")),
                },
                Download {
                    file: registry.join("b-0.1.0.crate"),
                    path: dir.fixed_output_path("b-0.1.0.crate", &flat(b"b")),
                },
            ]
        );
    }

    // a cold row whose member source the store already holds would hold it rather than add it,
    // and take no source-add step, so its start is refused naming that source. a row whose
    // sources the store lacks starts. the paths are two of jj's, as a round left one valid.
    #[test]
    fn a_cold_start_is_refused_when_the_store_holds_a_member_source() {
        let dir = StoreDir::default();
        let held = dir
            .parse("/nix/store/18f5sqfxz7g2wmaxyz6w5kfhzps9h567-jj-lib-0.47.1-source")
            .unwrap();
        let lacked = dir
            .parse("/nix/store/kkgsd9hydpa1q1biqik2cr9d442wassk-jj-core-0.47.1-source")
            .unwrap();
        let sources = [held.clone(), lacked.clone()];
        let refused = refuse_held(&sources, &HashSet::from([lacked.clone()]), &dir).unwrap_err();
        assert!(refused.contains(&dir.display(&held)), "{refused}");
        assert!(!refused.contains(&dir.display(&lacked)), "{refused}");
        assert!(refuse_held(&sources, &HashSet::from([held, lacked]), &dir).is_ok());
    }

    // a plan of a one-package workspace names that package's source, by the name a build adds it
    // under, and nothing it downloads. its caches land beside the workspace, which is why a cold
    // row's start plans a copy.
    #[test]
    fn a_workspace_s_plan_names_its_member_sources() {
        let toolchain = std::env::var_os(shikumi_rust::TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(
            workspace.path().join("Cargo.toml"),
            "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        // a plan asks Cargo with `--locked`, as a build does.
        std::fs::write(
            workspace.path().join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"p\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::create_dir(workspace.path().join("src")).unwrap();
        std::fs::write(workspace.path().join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        let sources = member_sources(
            &workspace.path().join("Cargo.toml"),
            Path::new(&toolchain),
            Selection::Default,
        )
        .unwrap();
        let names: Vec<&str> = sources.iter().map(StorePath::name).collect();
        assert_eq!(names, ["p-0.1.0-source"]);
        assert!(workspace.path().join(".shikumi").exists());
    }

    fn span(step: &str, unit: Option<&str>) -> Line {
        let step = shikumi_trace::Step::named(step).expect("a step the trace names");
        crate::trace_text::started(step, unit, (0, 1))
    }

    // a cold row compares cold builds, not cold networks: a Shikumi trace with a fetch's build,
    // which serves the whole build, fetched, and a unit's own derivation build isn't one.
    #[test]
    fn a_trace_that_built_a_fetch_says_it_fetched() {
        assert!(fetched(&[span("compile", Some("a")), span("build", None)]));
        assert!(!fetched(&[
            span("build", Some("a")),
            span("drv-write", None)
        ]));
    }
}
