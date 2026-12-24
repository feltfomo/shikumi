//! the units a workspace builds, and each one's action: Cargo's unit graph made into the engine's
//! units, with a library's build unit split into a metadata unit and a codegen unit, paired, and a
//! registry crate's unpacking as a unit of its own. how they fit together is in
//! docs/architecture/rust-backend.md, under Units.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_action::{Action, Family, Piece, Program, Template, Work, Writes, builder::BUILD_DIR};
use shikumi_derivation::{Labelled, Sha256, StoreDir, StoreName, StorePath};
use shikumi_engine::{Input, Pair, Plan, Unit, Warm};
use shikumi_rust_builder::{
    Command, Compile, Directive, Kind, Node, RELEASED, RunBuildScript, SEPARATOR, SOURCE,
    SOURCE_READS, Stage,
};

use crate::metadata::{Origin, Package};
use crate::source::{Files, Source};
use crate::unit_graph::{GraphUnit, Mode, Profile, TargetKind, UnitGraph};
use crate::{BUILDER, Host, RustError, Toolchain};

shikumi_contract::closed_set! {
    /// the output families a Rust unit builds in: Cargo's dev profile, with incremental state for
    /// the packages Cargo keeps it for, and without it for every other. the two never confirm each
    /// other, since they can give one crate different bytes.
    RustFamily {
        Dev = "rust-dev": "Cargo's dev profile without incremental state: registry and git packages, and every package where seeding isn't supported",
        DevIncremental = "rust-dev-incremental": "Cargo's dev profile with an incremental session: a path package's units on Linux, where seeding is supported",
    }
}

/// where in a unit's working directory rustc keeps an incremental session. the owned sandbox binds
/// the unit's session there, and under a derivation it's an empty directory that goes with the
/// build, in the builder's own directory where the daemon doesn't sandbox. the working directory is
/// fixed in either sandbox, since rustc 1.99.0 and 1.100.0 hash it into a session and drop one made
/// under another (`working_dir` is a tracked option,
/// `rustc_session/src/options.rs`).
fn incremental_dir() -> String {
    format!("{BUILD_DIR}/incremental")
}

/// a workspace's units, ready for the engine.
#[derive(Debug)]
pub struct RustPlan {
    units: Vec<Unit>,
    pairs: Vec<Pair>,
    recipes: Vec<Recipe>,
    /// the units whose outputs a build places in the worktree, which are its executables'.
    placed: Vec<usize>,
    pub(crate) packages: Vec<Pkg>,
    /// the crates an editor sees, for rust-project.json.
    pub(crate) crates: Vec<ProjectCrate>,
    toolchain: Toolchain,
    dir: StoreDir,
    host: Host,
    /// the workspace's root directory on this machine, as Cargo names it.
    root: PathBuf,
    /// what the units read that none of them makes: each package's source.
    inputs: Vec<Input>,
    /// whether units read their sources through a link at a fixed path and may keep incremental
    /// state: on Linux, where a unit runs in `/build` in either sandbox.
    fixed_paths: bool,
    /// the names of the store paths a compile's value can carry that a rebuild moves: each source
    /// added by content, and each binary a test reads at its store path.
    path_names: HashSet<String>,
    /// the sources a build script's run or a proc macro may list, which every unit reads at its
    /// store path.
    listed: shikumi_engine::Listed,
}

/// a variable a build script declared with `rerun-if-env-changed` that the caller's environment
/// sets and nothing gives the script's run. Shikumi never passes the caller's environment to a
/// unit, so the run didn't see it, and the build says so.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct HostVariable {
    pub variable: String,
    /// the package whose build script declared it.
    pub package: String,
}

impl std::fmt::Display for HostVariable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`{}` is set here and {}'s build script reads it, but Shikumi doesn't pass the \
             caller's environment to builds, so the script ran without it; a variable a build \
             needs is declared under `env` on the project or toolchain that builds it, which \
             unit builds don't receive yet",
            self.variable, self.package
        )
    }
}

/// a package as the plan builds it.
#[derive(Debug)]
pub(crate) struct Pkg {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) member: bool,
    pub(crate) source: PkgSource,
    /// what each of its compiles weighs: its source's files, or one for a registry crate, whose
    /// files aren't known until its unpack runs.
    compile_cost: NonZeroU32,
    /// the directory the package is in on this machine, for rust-project.json.
    pub(crate) disk: PathBuf,
    /// the path rustc names the package's directory by in what it writes: the same in any checkout.
    remap: String,
    declared: Vec<String>,
    /// what its manifest gives its units: a member's own, nothing for a package outside the
    /// workspace, whose lints are capped and whose tests aren't built.
    manifest: crate::manifests::Member,
    links: Option<String>,
    pub(crate) env: Vec<(String, String)>,
    /// the package's name, version and origin, which every one of its units' hashes start from.
    identity: String,
    /// whether its compiles keep an incremental session, as Cargo's dev profile does for a path
    /// package.
    incremental: bool,
    /// where it comes from: a path package's libraries' crate ids go above every other
    /// package's, since only an edit changes one (see [`crate::crate_id`]).
    origin: Origin,
}

#[derive(Debug)]
pub(crate) enum PkgSource {
    Store {
        path: StorePath,
        rel: String,
        /// what the source holds, which a unit's recorded reads are checked against.
        files: Arc<Files>,
    },
    /// a registry crate, which this unit unpacks.
    Unit(usize),
}

#[derive(Debug, Clone)]
pub(crate) struct TargetInfo {
    pub(crate) name: String,
    /// the target's name as a crate's, which rustc names its files after.
    pub(crate) crate_name: String,
    /// the target's root file, from the package's directory.
    pub(crate) root: String,
    pub(crate) edition: String,
    /// whether it's an executable, a binary or an example that builds one. Cargo names it to every
    /// compile of it with `CARGO_BIN_NAME`, a test's too. Cargo 1.99.0 and 1.100.0
    /// `fill_rustc_tool_env` (src/compiler/compilation.rs) sets it for any unit whose target
    /// `is_executable` (src/workspace/manifest.rs).
    pub(crate) executable: bool,
    /// whether it's built for the host, which Cargo gives `prefer-dynamic`. that's a proc macro's
    /// library, compiled or tested, since Cargo 1.99.0 and 1.100.0 set `for_host` from a target's
    /// `proc-macro` (`configure` in src/workspace/parser/targets.rs).
    pub(crate) for_host: bool,
    /// whether, built as a test, it's built with the test harness.
    pub(crate) harness: bool,
}

/// a crate rust-analyzer sees: a library, or a member's binary.
#[derive(Debug)]
pub(crate) struct ProjectCrate {
    pub(crate) pkg: usize,
    pub(crate) target: TargetInfo,
    pub(crate) features: Vec<String>,
    /// the unit whose output holds a proc macro's library, for a proc macro.
    pub(crate) proc_macro: Option<usize>,
    /// the package's build script run, whose `OUT_DIR`, cfgs and variables it sees.
    pub(crate) run: Option<usize>,
    /// direct dependencies, by crate, with the name the code calls each.
    pub(crate) deps: Vec<(usize, String)>,
}

#[derive(Debug)]
struct Recipe {
    pkg: usize,
    what: What,
    roles: Vec<Role>,
}

#[derive(Debug)]
enum What {
    Unpack {
        file: StorePath,
    },
    RunBuildScript {
        features: Vec<String>,
        profile: Profile,
    },
    Compile(Compiled),
    /// a library's node, which the engine writes rather than runs.
    Node,
}

#[derive(Debug)]
struct Compiled {
    target: TargetInfo,
    kind: Kind,
    stage: Stage,
    features: Vec<String>,
    profile: Profile,
    /// `-C metadata`.
    metadata: String,
}

/// what an input's output is to the unit reading it.
#[derive(Debug, Clone)]
enum Role {
    /// the unpacked registry crate the package's source is.
    Source,
    /// the package's own build script run.
    OwnRun,
    /// the compiled build script a run runs.
    Script,
    /// a dependency's build script run, with its `links` name.
    Links(String),
    /// a direct library: the file a compile reads it from, and the name the code calls it by.
    Library { file: String, direct: String },
    /// a library a node names, as a direct library of the node's own.
    Reached,
    /// a library's node, whose libraries a compile reads beside its direct ones.
    Node,
    /// a direct library's build script run, whose search paths a link takes.
    LinkSearch,
    /// a binary of the package, which its integration tests find through `CARGO_BIN_EXE_<name>`.
    Bin(String),
}

/// a unit's inputs in the order they were added, each once.
#[derive(Default)]
struct Inputs {
    units: Vec<usize>,
    roles: Vec<Role>,
    added: HashSet<usize>,
}

impl Inputs {
    fn add(&mut self, unit: usize, role: Role) {
        if self.added.insert(unit) {
            self.units.push(unit);
            self.roles.push(role);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryKind {
    Metadata,
    Rlib,
    ProcMacro,
}

/// the file a proc macro's unit leaves, which a project model names for an editor to load.
pub(crate) fn proc_macro_file(crate_name: &str) -> String {
    library_file(crate_name, LibraryKind::ProcMacro)
}

/// the file a library's unit leaves, by what reads it.
fn library_file(crate_name: &str, kind: LibraryKind) -> String {
    match kind {
        LibraryKind::Metadata => format!("lib{crate_name}.rmeta"),
        LibraryKind::Rlib => format!("lib{crate_name}.rlib"),
        LibraryKind::ProcMacro => format!("lib{crate_name}.so"),
    }
}

/// a library's nodes: the one a compile reading its metadata reads, and the one a link reads.
#[derive(Debug, Clone, Copy, Default)]
struct Nodes {
    metadata: Option<usize>,
    rlib: Option<usize>,
}

/// what a graph unit became.
#[derive(Debug, Clone, Copy)]
enum Made {
    /// not built here: a doctest, which rustdoc runs.
    Skipped,
    Library {
        metadata: Option<usize>,
        codegen: usize,
        proc_macro: bool,
    },
    Run(usize),
    Script(usize),
    Bin(usize),
    Test,
}

/// how far the depth-first walk of the graph has got with a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Visit {
    New,
    Open,
    Done,
}

/// the graph's units in an order where each comes after everything it depends on.
fn dependencies_first(graph: &UnitGraph) -> Result<Vec<usize>, RustError> {
    let cycle = |unit: usize| {
        RustError::Workspace(format!(
            "Cargo's graph has {} depending on itself",
            graph.units[unit].pkg_id
        ))
    };
    let mut state = vec![Visit::New; graph.units.len()];
    let mut order = Vec::with_capacity(graph.units.len());
    // an explicit stack: a chain of thousands of crates mustn't recurse that deep.
    for start in 0..graph.units.len() {
        if state[start] != Visit::New {
            continue;
        }
        state[start] = Visit::Open;
        let mut stack = vec![(start, 0usize)];
        while let Some((unit, next)) = stack.last_mut() {
            let (unit, dependencies) = (*unit, &graph.units[*unit].dependencies);
            if let Some(dependency) = dependencies.get(*next).map(|dep| dep.index) {
                *next += 1;
                match state[dependency] {
                    Visit::Open => return Err(cycle(dependency)),
                    Visit::Done => {}
                    Visit::New => {
                        state[dependency] = Visit::Open;
                        stack.push((dependency, 0));
                    }
                }
            } else {
                state[unit] = Visit::Done;
                order.push(unit);
                stack.pop();
            }
        }
    }
    Ok(order)
}

/// the CARGO_PKG_ variables Cargo gives every compile and build script of a package (Cargo
/// 1.99.0 and 1.100.0 `fill_env`, `src/compiler/compilation.rs`); each is set, empty when absent.
fn package_env(package: &Package) -> Vec<(String, String)> {
    let mut version = package.version.splitn(2, '-');
    let release = version.next().unwrap_or_default();
    let pre = version.next().unwrap_or_default();
    let mut parts = release.split('.');
    let mut part = || parts.next().unwrap_or_default().to_owned();
    let text = |value: &Option<String>| value.clone().unwrap_or_default();
    vec![
        ("CARGO_PKG_NAME".to_owned(), package.name.clone()),
        ("CARGO_PKG_VERSION".to_owned(), package.version.clone()),
        ("CARGO_PKG_VERSION_MAJOR".to_owned(), part()),
        ("CARGO_PKG_VERSION_MINOR".to_owned(), part()),
        ("CARGO_PKG_VERSION_PATCH".to_owned(), part()),
        ("CARGO_PKG_VERSION_PRE".to_owned(), pre.to_owned()),
        ("CARGO_PKG_AUTHORS".to_owned(), package.authors.join(":")),
        (
            "CARGO_PKG_DESCRIPTION".to_owned(),
            text(&package.description),
        ),
        ("CARGO_PKG_HOMEPAGE".to_owned(), text(&package.homepage)),
        ("CARGO_PKG_REPOSITORY".to_owned(), text(&package.repository)),
        ("CARGO_PKG_LICENSE".to_owned(), text(&package.license)),
        (
            "CARGO_PKG_LICENSE_FILE".to_owned(),
            text(&package.license_file),
        ),
        (
            "CARGO_PKG_RUST_VERSION".to_owned(),
            text(&package.rust_version),
        ),
        ("CARGO_PKG_README".to_owned(), text(&package.readme)),
    ]
}

/// what a planned unit is, from its graph unit's mode and target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Doctest,
    Run,
    Script,
    Library { proc_macro: bool },
    Bin,
    Test,
}

fn shape(unit: &GraphUnit) -> Result<Shape, RustError> {
    let target = &unit.target;
    Ok(match unit.mode {
        Mode::Doctest => Shape::Doctest,
        Mode::RunCustomBuild => Shape::Run,
        Mode::Test | Mode::Bench => Shape::Test,
        Mode::Build if target.is(TargetKind::CustomBuild) => Shape::Script,
        Mode::Build if target.is(TargetKind::ProcMacro) => Shape::Library { proc_macro: true },
        Mode::Build if target.is(TargetKind::Lib) || target.is(TargetKind::Rlib) => {
            Shape::Library { proc_macro: false }
        }
        Mode::Build if target.is(TargetKind::Bin) || target.is(TargetKind::Example) => Shape::Bin,
        _ => {
            return Err(RustError::Workspace(format!(
                "Cargo planned a {:?} unit of {} ({:?}), which Shikumi doesn't build",
                unit.mode, unit.pkg_id, target.kind
            )));
        }
    })
}

/// the plan's refusal of a graph whose units' profiles set what Shikumi doesn't give a unit's
/// command line, so it would build another program than Cargo's. it names each setting once, with
/// the first unit that has it and how many more do. a doctest isn't built, so its profile isn't
/// read.
fn unapplied(graph: &UnitGraph, host: &str) -> Result<(), RustError> {
    let mut found: BTreeMap<String, (&GraphUnit, usize)> = BTreeMap::new();
    for unit in graph.units.iter().filter(|unit| unit.mode != Mode::Doctest) {
        for setting in unit.profile.unapplied(host) {
            found
                .entry(setting)
                .and_modify(|(_, more)| *more += 1)
                .or_insert((unit, 0));
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    let lines: Vec<String> = found
        .iter()
        .map(|(setting, (unit, more))| {
            format!(
                "`{setting}`, in the profile of {}'s {} target `{}` ({:?}) and {more} more units",
                unit.pkg_id,
                unit.target.kind.first().map_or_else(
                    || "unnamed".to_owned(),
                    |kind| format!("{kind:?}").to_lowercase()
                ),
                unit.target.name,
                unit.mode,
            )
        })
        .collect();
    Err(RustError::Workspace(format!(
        "Shikumi doesn't apply these profile settings as Cargo does, so it would build another \
         program than Cargo's:\n- {}",
        lines.join("\n- ")
    )))
}

/// whether a compile links, needing rlibs and a linker.
fn links(kind: Kind) -> bool {
    kind != Kind::Lib
}

/// what the plan grows as it's made.
struct Making<'a> {
    graph: &'a UnitGraph,
    host: &'a Host,
    /// the version string rustc hashes into every crate's id.
    rustc_version: &'a str,
    packages: Vec<Pkg>,
    /// each graph unit's package.
    pkg_of: Vec<usize>,
    shapes: Vec<Shape>,
    made: Vec<Made>,
    /// each graph unit's `-C metadata`, filled dependencies first.
    hashes: Vec<String>,
    /// each library graph unit's nodes, for what reads its metadata and what reads its rlib.
    nodes: HashMap<usize, Nodes>,
    /// each library graph unit's package's build script run.
    run_of: HashMap<usize, usize>,
    units: Vec<Unit>,
    recipes: Vec<Recipe>,
    pairs: Vec<Pair>,
    crates: Vec<ProjectCrate>,
    /// each library graph unit's crate in `crates`.
    crate_of: HashMap<usize, usize>,
    names: HashSet<String>,
    /// whether units read their sources through the fixed link.
    fixed_paths: bool,
}

impl Making<'_> {
    fn push(&mut self, name: String, pkg: usize, what: What, inputs: Inputs) -> usize {
        self.units.push(Unit {
            name,
            inputs: inputs.units,
        });
        self.recipes.push(Recipe {
            pkg,
            what,
            roles: inputs.roles,
        });
        self.units.len() - 1
    }

    /// a unit's name, `<package>-<version>-<what>`, with its hash's start where a package's host
    /// copy and its target copy would otherwise share one.
    fn name(&mut self, g: usize, what: &str) -> String {
        let pkg = &self.packages[self.pkg_of[g]];
        let mut name = format!("{}-{}-{what}", pkg.name, pkg.version);
        if !self.names.insert(name.clone()) {
            name = format!("{name}-{}", &self.hashes[g][..8]);
            self.names.insert(name.clone());
        }
        name
    }

    fn target(&self, g: usize) -> Result<TargetInfo, RustError> {
        let unit = &self.graph.units[g];
        let pkg = &self.packages[self.pkg_of[g]];
        let root = unit.target.src_path.strip_prefix(&pkg.disk).map_err(|_| {
            RustError::Workspace(format!(
                "{}'s target {} is at {}, outside its package",
                pkg.name,
                unit.target.name,
                unit.target.src_path.display()
            ))
        })?;
        Ok(TargetInfo {
            name: unit.target.name.clone(),
            crate_name: unit.target.crate_name(),
            root: root.to_string_lossy().into_owned(),
            edition: unit.target.edition.clone(),
            executable: unit.target.is(TargetKind::Bin)
                || (unit.target.is(TargetKind::Example)
                    && unit.target.crate_types.iter().any(|kind| kind == "bin")),
            for_host: unit.target.is(TargetKind::ProcMacro),
            harness: pkg.manifest.harness(&unit.target),
        })
    }

    /// `-C metadata` for a graph unit, as Cargo keys its own (Cargo 1.99.0 and 1.100.0
    /// `compute_metadata`, `src/compiler/build_runner/compilation_files.rs`). it hashes the
    /// package's identity, target, mode, features and profile, the compiler, and the dependencies'
    /// hashes. nothing in it depends on where the workspace is checked out, so neither do the
    /// symbols it names. a library's is the first digest of that, and then of it with a count,
    /// that puts its crate id in its kind of package's half of the range (see
    /// [`crate::crate_id`]).
    fn hash(&self, g: usize) -> String {
        let unit = &self.graph.units[g];
        let mut deps: Vec<&str> = unit
            .dependencies
            .iter()
            .map(|dep| self.hashes[dep.index].as_str())
            .collect();
        deps.sort_unstable();
        let mut features = unit.features.clone();
        features.sort_unstable();
        let text = format!(
            "{}\n{:?}\n{}\n{:?}\n{}\n{:?}\n{}\n{}",
            self.packages[self.pkg_of[g]].identity,
            unit.target.kind,
            unit.target.name,
            unit.mode,
            features.join(","),
            unit.profile,
            self.host.version,
            deps.join(",")
        );
        match self.shapes[g] {
            Shape::Library { proc_macro: false } => crate::crate_id::metadata(
                &text,
                &unit.target.crate_name(),
                self.packages[self.pkg_of[g]].origin == Origin::Path,
                self.rustc_version,
            ),
            _ => Sha256::digest(text.as_bytes()),
        }
        .to_hex()
    }

    fn source_input(&self, inputs: &mut Inputs, pkg: usize) {
        if let PkgSource::Unit(unit) = self.packages[pkg].source {
            inputs.add(unit, Role::Source);
        }
    }

    /// the libraries a graph unit reads directly. each comes with the name the code calls it by,
    /// the unit a compile reads it from, the file it reads there, and its node when it reaches
    /// further. the file is the metadata when the compile doesn't link and the rlib when it does,
    /// and a proc macro's library either way. a proc macro's node is never read, since a compile
    /// loads a proc macro rather than reading through it.
    fn direct(&self, g: usize, linking: bool) -> Vec<(String, usize, String, Option<usize>)> {
        let mut direct = Vec::new();
        for dep in &self.graph.units[g].dependencies {
            let Made::Library {
                metadata,
                codegen,
                proc_macro,
            } = self.made[dep.index]
            else {
                continue;
            };
            let crate_name = self.graph.units[dep.index].target.crate_name();
            let (unit, kind) = match (proc_macro, linking, metadata) {
                (true, _, _) => (codegen, LibraryKind::ProcMacro),
                (false, false, Some(metadata)) => (metadata, LibraryKind::Metadata),
                (false, _, _) => (codegen, LibraryKind::Rlib),
            };
            let node = self
                .nodes
                .get(&dep.index)
                .and_then(|nodes| if linking { nodes.rlib } else { nodes.metadata });
            direct.push((
                dep.extern_crate_name.clone(),
                unit,
                library_file(&crate_name, kind),
                node.filter(|_| !proc_macro),
            ));
        }
        direct
    }

    /// a compile's inputs from libraries: its direct ones, with the nodes that name what they
    /// reach, and when it links, the build script runs whose search paths it needs. a library
    /// records the proc macros it used, so whatever loads it has to find those too, which its
    /// node names.
    fn library_inputs(&self, inputs: &mut Inputs, g: usize, linking: bool) {
        for (name, unit, file, node) in self.direct(g, linking) {
            inputs.add(unit, Role::Library { file, direct: name });
            if let Some(node) = node {
                inputs.add(node, Role::Node);
            }
        }
        if linking {
            self.search_inputs(inputs, g);
        }
    }

    /// the build script runs of a graph unit's direct libraries, whose search paths a link takes.
    fn search_inputs(&self, inputs: &mut Inputs, g: usize) {
        for dep in &self.graph.units[g].dependencies {
            if matches!(self.made[dep.index], Made::Library { .. })
                && let Some(&run) = self.run_of.get(&dep.index)
            {
                inputs.add(run, Role::LinkSearch);
            }
        }
    }

    /// a library's two nodes, each naming what a compile reading the library needs beside it, as
    /// docs/architecture/rust-backend.md says under Reach nodes. none for a library with no
    /// library below it.
    fn make_nodes(&mut self, g: usize, pkg: usize) -> Nodes {
        let mut nodes = Nodes::default();
        for linking in [false, true] {
            let mut inputs = Inputs::default();
            for (_, unit, _, node) in self.direct(g, linking) {
                inputs.add(unit, Role::Reached);
                if let Some(node) = node {
                    inputs.add(node, Role::Node);
                }
            }
            if inputs.units.is_empty() {
                continue;
            }
            if linking {
                self.search_inputs(&mut inputs, g);
            }
            let name = self.name(
                g,
                if linking {
                    "rlib-node"
                } else {
                    "metadata-node"
                },
            );
            let unit = self.push(name, pkg, What::Node, inputs);
            match linking {
                false => nodes.metadata = Some(unit),
                true => nodes.rlib = Some(unit),
            }
        }
        nodes
    }

    /// the package's own build script run, if this graph unit reads one.
    fn own_run(&self, g: usize) -> Option<usize> {
        self.graph.units[g]
            .dependencies
            .iter()
            .find_map(|dep| match self.made[dep.index] {
                Made::Run(run) if self.pkg_of[dep.index] == self.pkg_of[g] => Some(run),
                _ => None,
            })
    }

    /// the direct dependencies an editor sees for a crate: libraries and proc macros.
    fn project_deps(&self, g: usize) -> Vec<(usize, String)> {
        self.graph.units[g]
            .dependencies
            .iter()
            .filter_map(|dep| {
                let index = *self.crate_of.get(&dep.index)?;
                Some((index, dep.extern_crate_name.clone()))
            })
            .collect()
    }

    fn make(&mut self, g: usize) -> Result<(), RustError> {
        let unit = &self.graph.units[g];
        let pkg = self.pkg_of[g];
        let (features, profile) = (unit.features.clone(), unit.profile.clone());
        let compiled = |target: TargetInfo, kind, stage, metadata: &str| {
            What::Compile(Compiled {
                target,
                kind,
                stage,
                features: features.clone(),
                profile: profile.clone(),
                metadata: metadata.to_owned(),
            })
        };
        let hash = self.hashes[g].clone();
        let made = match self.shapes[g] {
            Shape::Doctest => Made::Skipped,
            Shape::Script => {
                let mut inputs = Inputs::default();
                self.source_input(&mut inputs, pkg);
                self.library_inputs(&mut inputs, g, true);
                let target = TargetInfo {
                    crate_name: "build_script_build".to_owned(),
                    ..self.target(g)?
                };
                let what = compiled(target, Kind::BuildScript, Stage::Full, &hash);
                let name = self.name(g, "build-script");
                Made::Script(self.push(name, pkg, what, inputs))
            }
            Shape::Run => {
                let mut inputs = Inputs::default();
                for dep in &unit.dependencies {
                    match self.made[dep.index] {
                        Made::Script(script) => inputs.add(script, Role::Script),
                        Made::Run(run) => {
                            if let Some(links) = &self.packages[self.pkg_of[dep.index]].links {
                                inputs.add(run, Role::Links(links.clone()));
                            }
                        }
                        _ => {}
                    }
                }
                self.source_input(&mut inputs, pkg);
                let name = self.name(g, "build-run");
                let what = What::RunBuildScript {
                    features: features.clone(),
                    profile: profile.clone(),
                };
                Made::Run(self.push(name, pkg, what, inputs))
            }
            Shape::Library { proc_macro } => {
                let target = self.target(g)?;
                let mut inputs = Inputs::default();
                self.source_input(&mut inputs, pkg);
                let run = self.own_run(g);
                if let Some(run) = run {
                    inputs.add(run, Role::OwnRun);
                }
                self.library_inputs(&mut inputs, g, proc_macro);
                let (metadata, codegen) = if proc_macro {
                    let what = compiled(target.clone(), Kind::ProcMacro, Stage::Full, &hash);
                    let name = self.name(g, "proc-macro");
                    (None, self.push(name, pkg, what, inputs))
                } else {
                    let again = Inputs {
                        units: inputs.units.clone(),
                        roles: inputs.roles.clone(),
                        added: inputs.added.clone(),
                    };
                    let stopped = compiled(target.clone(), Kind::Lib, Stage::Metadata, &hash);
                    let full = compiled(target.clone(), Kind::Lib, Stage::Full, &hash);
                    let name = self.name(g, "metadata");
                    let metadata = self.push(name, pkg, stopped, inputs);
                    let name = self.name(g, "codegen");
                    let codegen = self.push(name, pkg, full, again);
                    // where units read their source through the fixed link, the builder records
                    // what they read beside the metadata, which the metadata unit's output holds
                    // too.
                    let mut files = vec![library_file(&target.crate_name, LibraryKind::Metadata)];
                    if self.fixed_paths {
                        files.push(SOURCE_READS.to_owned());
                    }
                    self.pairs.push(Pair {
                        metadata,
                        codegen,
                        line: RELEASED.to_owned(),
                        files,
                    });
                    (Some(metadata), codegen)
                };
                if !proc_macro {
                    let nodes = self.make_nodes(g, pkg);
                    self.nodes.insert(g, nodes);
                }
                if let Some(run) = run {
                    self.run_of.insert(g, run);
                }
                let deps = self.project_deps(g);
                self.crate_of.insert(g, self.crates.len());
                self.crates.push(ProjectCrate {
                    pkg,
                    target,
                    features: features.clone(),
                    proc_macro: proc_macro.then_some(codegen),
                    run,
                    deps,
                });
                Made::Library {
                    metadata,
                    codegen,
                    proc_macro,
                }
            }
            Shape::Bin | Shape::Test => {
                let target = self.target(g)?;
                let mut inputs = Inputs::default();
                self.source_input(&mut inputs, pkg);
                let run = self.own_run(g);
                if let Some(run) = run {
                    inputs.add(run, Role::OwnRun);
                }
                self.library_inputs(&mut inputs, g, true);
                for dep in &unit.dependencies {
                    if let Made::Bin(bin) = self.made[dep.index] {
                        let name = self.graph.units[dep.index].target.name.clone();
                        inputs.add(bin, Role::Bin(name));
                    }
                }
                let is_test = self.shapes[g] == Shape::Test;
                let what_name = match (is_test, unit.target.is(TargetKind::Bin)) {
                    (false, _) if unit.target.is(TargetKind::Example) => {
                        format!("example-{}", target.name)
                    }
                    (false, _) => format!("bin-{}", target.name),
                    (true, true) => format!("test-bin-{}", target.name),
                    (true, false) if unit.target.is(TargetKind::Test) => {
                        format!("test-{}", target.name)
                    }
                    (true, false) if unit.target.is(TargetKind::Bench) => {
                        format!("bench-{}", target.name)
                    }
                    (true, false) if unit.target.is(TargetKind::Example) => {
                        format!("test-example-{}", target.name)
                    }
                    (true, false) => "test-lib".to_owned(),
                };
                if !is_test && self.packages[pkg].member {
                    let deps = self.project_deps(g);
                    self.crates.push(ProjectCrate {
                        pkg,
                        target: target.clone(),
                        features: features.clone(),
                        proc_macro: None,
                        run,
                        deps,
                    });
                }
                let kind = if is_test { Kind::Test } else { Kind::Bin };
                let what = compiled(target, kind, Stage::Full, &hash);
                let name = self.name(g, &what_name);
                let made = self.push(name, pkg, what, inputs);
                if is_test { Made::Test } else { Made::Bin(made) }
            }
        };
        self.made[g] = made;
        Ok(())
    }
}

/// the packages a unit runs a program of the package's own over the source of. that's a build
/// script's run, and a compile that loads a proc macro, either of which may list the source's
/// directories. a compile that loads none reads only the files its module tree and attributes
/// name, and lists no source directory. rustc 1.99.0 and 1.100.0 probe a module's two candidate
/// files (rustc_expand/src/module.rs). `include!` and its kin load the one file named
/// (`expand_include` and `load_binary_file`, rustc_builtin_macros/src/source_util.rs).
fn listing(units: &[Unit], recipes: &[Recipe]) -> BTreeSet<usize> {
    let loads_proc_macro = |unit: usize| {
        units[unit].inputs.iter().any(|&input| {
            matches!(&recipes[input].what, What::Compile(compiled) if compiled.kind == Kind::ProcMacro)
        })
    };
    recipes
        .iter()
        .enumerate()
        .filter(|(unit, recipe)| match &recipe.what {
            What::RunBuildScript { .. } => true,
            What::Compile(_) => loads_proc_macro(*unit),
            What::Unpack { .. } | What::Node => false,
        })
        .map(|(_, recipe)| recipe.pkg)
        .collect()
}

/// the sources of the packages in `listing`, for the engine to put in the store before the first
/// compile, with `inputs` less the tree of each one read from disk. the owned sandbox then shows
/// it at its store path, as it does a registry crate's that its unpack unit makes. why is in
/// docs/architecture/rust-sources.md, under Which units see a tree.
fn listed(
    packages: &[Pkg],
    listing: &BTreeSet<usize>,
    inputs: Vec<Input>,
) -> (Vec<Input>, shikumi_engine::Listed) {
    let read_from_disk: HashSet<&StorePath> = listing
        .iter()
        .filter_map(|&pkg| match &packages[pkg].source {
            PkgSource::Store { path, .. } => Some(path),
            PkgSource::Unit(_) => None,
        })
        .collect();
    let mut listed = shikumi_engine::Listed {
        inputs: Vec::new(),
        units: listing
            .iter()
            .filter_map(|&pkg| match &packages[pkg].source {
                PkgSource::Unit(unpack) => Some(*unpack),
                PkgSource::Store { .. } => None,
            })
            .collect(),
    };
    let inputs = inputs
        .into_iter()
        .enumerate()
        .map(|(at, input)| match input {
            Input::Added {
                address,
                nar_size,
                nar,
                ..
            } if read_from_disk.contains(address.path()) => {
                listed.inputs.push(at);
                Input::Added {
                    address,
                    nar_size,
                    nar,
                    tree: None,
                }
            }
            input => input,
        })
        .collect();
    (inputs, listed)
}

impl RustPlan {
    /// the plan of what Cargo and rustc answered, `asked`, with each package's source.
    pub(crate) fn new(
        dir: &StoreDir,
        toolchain: Toolchain,
        asked: crate::ask::Asked,
        mut sources: HashMap<String, Source>,
        inputs: Vec<Input>,
    ) -> Result<Self, RustError> {
        let crate::ask::Asked {
            host,
            metadata,
            graph,
            members: manifests,
            ..
        } = asked;
        let (metadata, graph) = (&metadata, &graph);
        unapplied(graph, &host.triple)?;
        let members: BTreeSet<&str> = metadata
            .workspace_members
            .iter()
            .map(String::as_str)
            .collect();
        let by_id: HashMap<&str, &Package> = metadata
            .packages
            .iter()
            .map(|package| (package.id.as_str(), package))
            .collect();
        let mut index: HashMap<&str, usize> = HashMap::new();
        let fixed_paths = toolchain.system.ends_with("-linux");
        let rustc_version = host.crate_id_version()?;
        let mut making = Making {
            graph,
            host: &host,
            rustc_version,
            packages: Vec::new(),
            pkg_of: Vec::with_capacity(graph.units.len()),
            shapes: graph.units.iter().map(shape).collect::<Result<_, _>>()?,
            made: vec![Made::Skipped; graph.units.len()],
            hashes: vec![String::new(); graph.units.len()],
            nodes: HashMap::new(),
            run_of: HashMap::new(),
            units: Vec::new(),
            recipes: Vec::new(),
            pairs: Vec::new(),
            crates: Vec::new(),
            crate_of: HashMap::new(),
            names: HashSet::new(),
            fixed_paths,
        };
        for unit in &graph.units {
            let id = unit.pkg_id.as_str();
            if let Some(&p) = index.get(id) {
                making.pkg_of.push(p);
                continue;
            }
            let package = by_id.get(id).ok_or_else(|| {
                RustError::Workspace(format!(
                    "Cargo's graph names {id}, which cargo metadata doesn't"
                ))
            })?;
            let p = making.packages.len();
            let (source, compile_cost) = match sources.remove(id) {
                Some(Source::Store { path, rel, files }) => {
                    let count = u32::try_from(files.under(&rel).count()).unwrap_or(u32::MAX);
                    let cost = NonZeroU32::new(count).unwrap_or(NonZeroU32::MIN);
                    (PkgSource::Store { path, rel, files }, cost)
                }
                Some(Source::Crate { file }) => {
                    let name = format!("{}-{}-src", package.name, package.version);
                    making.names.insert(name.clone());
                    let unpack = making.push(name, p, What::Unpack { file }, Inputs::default());
                    (PkgSource::Unit(unpack), NonZeroU32::MIN)
                }
                None => {
                    return Err(RustError::Workspace(format!(
                        "{} {} has no source",
                        package.name, package.version
                    )));
                }
            };
            let member = members.contains(id);
            let disk = package
                .manifest_path
                .parent()
                .expect("a manifest is in a directory")
                .to_owned();
            let in_workspace = disk
                .strip_prefix(&metadata.workspace_root)
                .ok()
                .filter(|_| member)
                .map(|rel| match rel.to_string_lossy().into_owned() {
                    rel if rel.is_empty() => ".".to_owned(),
                    rel => rel,
                });
            let origin = package.origin();
            // what a unit's identity calls where its package comes from. a change here changes
            // every unit's hash.
            let named = match (origin, member) {
                (Origin::Path, true) => "path",
                (Origin::Path | Origin::Git, _) => "local",
                (Origin::Registry, _) => "registry",
            };
            making.packages.push(Pkg {
                name: package.name.clone(),
                version: package.version.clone(),
                member,
                source,
                compile_cost,
                remap: in_workspace
                    .unwrap_or_else(|| format!("{}-{}", package.name, package.version)),
                disk,
                declared: package.features.keys().cloned().collect(),
                manifest: manifests.get(id).cloned().unwrap_or_default(),
                links: package.links.clone(),
                env: package_env(package),
                identity: format!("{}\n{}\n{named}", package.name, package.version),
                // Cargo keeps incremental state for a path package, never a registry or git one
                // (Cargo 1.99.0 and 1.100.0 `profiles.rs`).
                incremental: fixed_paths && origin == Origin::Path,
                origin,
            });
            index.insert(id, p);
            making.pkg_of.push(p);
        }
        let order = dependencies_first(graph)?;
        for &g in &order {
            making.hashes[g] = making.hash(g);
        }
        for &g in &order {
            making.make(g)?;
        }
        let Making {
            packages,
            units,
            recipes,
            pairs,
            crates,
            ..
        } = making;
        let sources = packages.iter().filter_map(|pkg| match &pkg.source {
            PkgSource::Store { path, .. } => Some(path.store_name().as_str().to_owned()),
            PkgSource::Unit(_) => None,
        });
        // a binary a test runs keeps its store path in `CARGO_BIN_EXE_<name>`, since the test
        // runs it after the build, where no named path is bound. its session compares it by name.
        let binaries = units.iter().zip(&recipes).flat_map(|(unit, recipe)| {
            unit.inputs
                .iter()
                .zip(&recipe.roles)
                .filter(|(_, role)| matches!(role, Role::Bin(_)))
                .map(|(input, _)| units[*input].name.clone())
        });
        let path_names = sources.chain(binaries).collect();
        let (inputs, listed) = listed(&packages, &listing(&units, &recipes), inputs);
        let is_placed = |recipe: &Recipe| {
            matches!(&recipe.what, What::Compile(compiled)
                if matches!(compiled.kind, Kind::Bin | Kind::Test))
        };
        let placed = recipes
            .iter()
            .enumerate()
            .filter(|(_, recipe)| is_placed(recipe))
            .map(|(unit, _)| unit)
            .collect();
        Ok(Self {
            placed,
            units,
            pairs,
            recipes,
            packages,
            crates,
            toolchain,
            dir: dir.clone(),
            host,
            root: metadata.workspace_root.clone(),
            inputs,
            fixed_paths,
            path_names,
            listed,
        })
    }

    /// every variable a build script run of this build declared that `set` says the caller's
    /// environment has and the run wasn't given, once each, sorted. they're read from each run's
    /// directives in its output, where `on_disk` says it is, with `outputs` each unit's output in
    /// plan order. only names are asked of `set`, so no value is read, and none can reach what
    /// this returns.
    // TODO: waits on the variables projects and toolchains declare reaching unit builds, which the
    // shells own. once they do, a declared one is given to the run rather than named here.
    pub fn host_variables(
        &self,
        outputs: &[StorePath],
        on_disk: impl Fn(&StorePath) -> PathBuf,
        set: impl Fn(&str) -> bool,
    ) -> Vec<HostVariable> {
        let mut found = BTreeSet::new();
        for (unit, recipe) in self.recipes.iter().enumerate() {
            if !matches!(recipe.what, What::RunBuildScript { .. }) {
                continue;
            }
            let Some(directives) = directives(&on_disk(&outputs[unit])) else {
                continue;
            };
            let inputs: Vec<StorePath> = self.units[unit]
                .inputs
                .iter()
                .map(|&input| outputs[input].clone())
                .collect();
            let Ok(action) = self.make(unit, &inputs) else {
                continue;
            };
            let given = action.environment(&self.dir, "/out", 1);
            for directive in directives {
                let Directive::RerunIfEnvChanged(variable) = directive else {
                    continue;
                };
                // the builder gives a run `OUT_DIR` and its `links` dependencies' `DEP_`
                // variables, and an executor sets its own. none of them comes from the caller.
                let given = given.contains_key(&variable)
                    || variable == "OUT_DIR"
                    || variable.starts_with("DEP_")
                    || !Action::can_set(&variable);
                if !given && set(&variable) {
                    found.insert(HostVariable {
                        variable,
                        package: self.packages[recipe.pkg].name.clone(),
                    });
                }
            }
        }
        found.into_iter().collect()
    }

    /// whether path packages keep incremental sessions, which seeding needs: only where units
    /// run at fixed paths.
    pub fn keeps_sessions(&self) -> bool {
        self.fixed_paths
    }

    /// whether `unit` is a node, a file the engine writes rather than runs a program for.
    pub(crate) fn is_node(&self, unit: usize) -> bool {
        matches!(self.recipes[unit].what, What::Node)
    }

    /// the workspace's root directory, which roots its outputs under `.shikumi/`.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// the workspace's binaries and test executables, in plan order: what `cargo test --no-run`
    /// leaves to run.
    pub fn executables(&self) -> impl Iterator<Item = Executable<'_>> {
        self.recipes
            .iter()
            .enumerate()
            .filter_map(|(unit, recipe)| match &recipe.what {
                What::Compile(compiled) if matches!(compiled.kind, Kind::Bin | Kind::Test) => {
                    Some(Executable {
                        unit,
                        test: compiled.kind == Kind::Test,
                        package: &self.packages[recipe.pkg].name,
                        directory: &self.packages[recipe.pkg].disk,
                        target: &compiled.target.name,
                        file: &compiled.target.crate_name,
                    })
                }
                _ => None,
            })
    }
}

/// a binary or a test executable the plan links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Executable<'a> {
    /// its unit, whose output holds it.
    pub unit: usize,
    /// whether it runs tests rather than being a binary of its package.
    pub test: bool,
    pub package: &'a str,
    /// the package's directory on this machine, which Cargo runs its tests from.
    pub directory: &'a Path,
    pub target: &'a str,
    /// its file in the unit's output, which rustc names after the crate.
    pub file: &'a str,
}

/// the builder's [`shikumi_rust_builder::TOOL_RAN`] line as the engine's tool run, each of the
/// builder's steps as the trace part it is.
fn tool_run(line: &str) -> Option<shikumi_engine::ToolRun> {
    use shikumi_rust_builder::BuilderStep;
    use shikumi_trace::SetupPart;
    let read = shikumi_rust_builder::tool_ran(line)?;
    let part = |step: BuilderStep| match step {
        BuilderStep::Start => SetupPart::ProgramStart,
        BuilderStep::WorkDirs => SetupPart::WorkDirs,
        BuilderStep::SourceLink => SetupPart::SourceLink,
        BuilderStep::Reach => SetupPart::Reach,
        BuilderStep::LibraryLinks => SetupPart::LibraryLinks,
        BuilderStep::Command => SetupPart::Command,
        BuilderStep::Token => SetupPart::Token,
        BuilderStep::MoveOutputs => SetupPart::MoveOutputs,
        BuilderStep::Reads => SetupPart::Reads,
        BuilderStep::WorkRemoval => SetupPart::WorkRemoval,
        BuilderStep::EnvReads => SetupPart::EnvReads,
        BuilderStep::NamedLink => SetupPart::NamedLink,
    };
    Some(shikumi_engine::ToolRun {
        start_ns: read.start_ns,
        end_ns: read.end_ns,
        steps: read
            .steps
            .into_iter()
            .map(|(step, at)| (part(step), at))
            .collect(),
        release: read.release,
        finished: read.finished,
    })
}

impl Plan for RustPlan {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn inputs(&self) -> &[Input] {
        &self.inputs
    }

    fn tools(&self) -> shikumi_engine::Tools<'_> {
        shikumi_engine::Tools {
            paths: &self.toolchain.paths,
            references: &self.toolchain.references,
        }
    }

    fn placed(&self) -> &[usize] {
        &self.placed
    }

    fn pairs(&self) -> &[Pair] {
        &self.pairs
    }

    fn cost(&self, unit: usize) -> NonZeroU32 {
        let recipe = &self.recipes[unit];
        match &recipe.what {
            What::Compile(_) => self.packages[recipe.pkg].compile_cost,
            What::Unpack { .. } | What::RunBuildScript { .. } | What::Node => NonZeroU32::MIN,
        }
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        self.make(unit, inputs).map_err(|error| error.to_string())
    }

    fn node(
        &self,
        unit: usize,
        inputs: &[StorePath],
    ) -> Result<Option<shikumi_engine::Node>, String> {
        let recipe = &self.recipes[unit];
        let What::Node = recipe.what else {
            return Ok(None);
        };
        reach_node(&self.dir, &recipe.roles, inputs).map(Some)
    }

    fn warm(
        &self,
        unit: usize,
        inputs: &[StorePath],
        action: &Action,
        env: &BTreeMap<String, String>,
        on_disk: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<Warm> {
        let key = self.session_key(unit, inputs, action, on_disk)?.digest();
        // rustc's environment is the sandbox's and what the builder adds from the package's build
        // script run, through the one function the builder uses to add it.
        let mut env = env.clone();
        let recipe = &self.recipes[unit];
        for (role, input) in recipe.roles.iter().zip(inputs) {
            if matches!(role, Role::OwnRun) {
                let run = PathBuf::from(self.display(input));
                let directives = shikumi_rust_builder::recorded_from(&on_disk(input), &run).ok()?;
                env.extend(shikumi_rust_builder::compile_env(&run, &directives));
            }
        }
        Some(Warm {
            key,
            bound_at: PathBuf::from(incremental_dir()),
            reads: PathBuf::from(shikumi_rust_builder::READS),
            work: Some(shikumi_engine::WarmWork {
                path: PathBuf::from(shikumi_rust_builder::RUSTC_WORK),
                place: shikumi_rust_builder::PLACE.to_owned(),
            }),
            env,
        })
    }

    fn tool_ran(&self, line: &str) -> Option<shikumi_engine::ToolRun> {
        tool_run(line)
    }

    fn takes_tokens(&self) -> bool {
        true
    }

    fn listed(&self) -> shikumi_engine::Listed {
        self.listed.clone()
    }

    // an unpack runs tar, and a node is a file the engine writes.
    fn compiles(&self, unit: usize) -> bool {
        match self.recipes[unit].what {
            What::Compile(_) | What::RunBuildScript { .. } => true,
            What::Unpack { .. } | What::Node => false,
        }
    }

    // an integration test starts each binary `CARGO_BIN_EXE_<name>` names, at its store path.
    fn runs(&self, unit: usize) -> Vec<usize> {
        self.units[unit]
            .inputs
            .iter()
            .zip(&self.recipes[unit].roles)
            .filter(|(_, role)| matches!(role, Role::Bin(_)))
            .map(|(input, _)| *input)
            .collect()
    }

    // a session's reads name the source's store path when the crate read CARGO_MANIFEST_DIR, and
    // a binary's when a test read CARGO_BIN_EXE_<name>. an edit moves either, but the value names
    // the same source or binary. rustc expands `env!` afresh in every session, so the two are
    // compared with each such path as its name.
    fn suits(&self, env: &BTreeMap<String, String>, reads: &str) -> Result<(), String> {
        let env: BTreeMap<&str, String> = env
            .iter()
            .map(|(name, value)| (name.as_str(), self.hashless(value)))
            .collect();
        let reads = self.hashless(reads);
        match shikumi_rust_builder::unsuited(&reads, |name| env.get(name).map(String::as_str)) {
            None => Ok(()),
            Some(name) => Err(format!("`{name}` isn't what the session's compile read")),
        }
    }

    // a package's source holds more than any one of its units reads, so a compile or a build
    // script run is keyed without it and found again by what it read.
    fn source_reads_key(&self, unit: usize, _: &[StorePath], action: &Action) -> Option<Sha256> {
        let recipe = &self.recipes[unit];
        let (PkgSource::Store { path, .. }, What::Compile(_) | What::RunBuildScript { .. }) =
            (&self.packages[recipe.pkg].source, &recipe.what)
        else {
            return None;
        };
        Some(action.key_standing_in(&self.dir, path))
    }

    fn source_reads_hold(&self, unit: usize, reads: &str) -> bool {
        match &self.packages[self.recipes[unit].pkg].source {
            PkgSource::Store { files, .. } => crate::reads::hold(reads, files),
            PkgSource::Unit(_) => false,
        }
    }

    fn source_reads_of(
        &self,
        unit: usize,
        _: &Action,
        output: &Path,
        references: &BTreeSet<StorePath>,
    ) -> Option<String> {
        let recipe = &self.recipes[unit];
        let PkgSource::Store { path, rel, files } = &self.packages[recipe.pkg].source else {
            return None;
        };
        // an output that names its source holds what that source held, not only what it read,
        // so it can't stand for a unit whose source holds other files.
        if references.contains(path) {
            return None;
        }
        let reads = match &recipe.what {
            What::Compile(_) => {
                let text = std::fs::read_to_string(output.join(SOURCE_READS)).ok()?;
                crate::reads::compiled(&text, files)?
            }
            What::RunBuildScript { .. } => crate::reads::ran(&directives(output)?, rel, files),
            What::Unpack { .. } | What::Node => return None,
        };
        crate::reads::render(&reads)
    }
}

/// the directives a build script run at `output` on disk recorded.
fn directives(output: &Path) -> Option<Vec<Directive>> {
    shikumi_rust_builder::recorded_from(output, output).ok()
}

/// the directives of the build script run at `output` on disk that the builder gives rustc as
/// flags, in the order it recorded them, with the run's path written as one name.
fn run_flags(output: &Path) -> Option<String> {
    let flags: Vec<Directive> = shikumi_rust_builder::recorded_from(output, Path::new("<run>"))
        .ok()?
        .into_iter()
        .filter(|directive| {
            matches!(
                directive,
                Directive::Cfg(_)
                    | Directive::CheckCfg(_)
                    | Directive::LinkLib(_)
                    | Directive::LinkSearch(_)
                    | Directive::LinkArg(..)
            )
        })
        .collect();
    Some(shikumi_rust_builder::render(&flags))
}

/// what makes one incremental session unusable for another compile. rustc 1.99.0 and 1.100.0 drop
/// a session from another compiler or with other tracked options
/// (`rustc_incremental/src/persist/load.rs`). a seed it drops costs more than none, so a different
/// value for any field is a miss.
///
/// the compile's environment reads aren't here. they're known only once a session exists, and are
/// checked against its recorded ones before it's seeded. an edit to the crate's own sources or a
/// dependency's reaches a compile as store paths, which the key names by their unit, so it changes
/// nothing here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionKey {
    pub(crate) family: RustFamily,
    /// every tool the compile runs, by its store path, which fixes the exact rustc.
    pub(crate) toolchain: Vec<String>,
    /// the target triple the crate compiles for.
    pub(crate) target: String,
    /// rustc's arguments, with each input's store path named by its unit.
    pub(crate) flags: Vec<String>,
    /// the features the crate is built with, as Cargo resolved them.
    pub(crate) features: Vec<String>,
    /// the flags the package's build script run gives rustc, its cfgs and link directives, with
    /// the run's path written as one name. a run that gives others has another key, and a rerun
    /// that gives the same ones keeps it.
    pub(crate) cfgs: Option<String>,
    /// the compile's environment, with each input's store path named by its unit.
    pub(crate) env: Vec<(String, String)>,
}

impl SessionKey {
    /// the key as the engine keys a session, each field labelled and length-prefixed, so no two
    /// keys write the same text.
    pub(crate) fn digest(&self) -> Sha256 {
        // every field by name, with no `..`, so a field added to the key fails to build here
        // until it's digested.
        let Self {
            family,
            toolchain,
            target,
            flags,
            features,
            cfgs,
            env,
        } = self;
        let mut key = Labelled::default();
        key.field("family", family.as_str());
        for tool in toolchain {
            key.field("tool", tool);
        }
        key.field("target", target);
        for flag in flags {
            key.field("flag", flag);
        }
        for feature in features {
            key.field("feature", feature);
        }
        if let Some(cfgs) = cfgs {
            key.field("cfgs", cfgs);
        }
        for (name, value) in env {
            key.field("env", name);
            key.field("value", value);
        }
        key.finish()
    }
}

/// the action that unpacks a registry crate's `.crate` file into its output: GNU tar, under the
/// builder's `wait`.
fn unpack(
    toolchain: &Toolchain,
    dir: &StoreDir,
    name: StoreName,
    family: Family,
    file: &StorePath,
) -> Result<Action, RustError> {
    let mut action = Action::new(
        name,
        family,
        Work::Unpack,
        Writes::Directory,
        toolchain.system.clone(),
        builder(toolchain),
        toolchain.witness.clone(),
    );
    for arg in Command::Wait.args() {
        action = action.arg(Template::text(arg));
    }
    Ok(action
        .arg(SEPARATOR)
        .arg(Template::text(format!(
            "{}/bin/tar",
            dir.display(&toolchain.tar)
        )))
        .arg("--extract")
        .arg("--gzip")
        .arg("--file")
        .arg(Template::text(dir.display(file)))
        .arg("--strip-components=1")
        .arg(Template::new(vec![
            Piece::Text("--one-top-level=".to_owned()),
            Piece::Output,
        ]))
        .env(
            "PATH",
            Template::text(format!("{}/bin", dir.display(&toolchain.gzip))),
        )?
        .input(file.clone())
        .input(toolchain.tar.clone())
        .input(toolchain.gzip.clone()))
}

/// the builder as an action's program.
fn builder(toolchain: &Toolchain) -> Program {
    Program {
        package: toolchain.builder.clone(),
        path: BUILDER.to_owned(),
    }
}

/// a profile's debuginfo as rustc's `-C debuginfo` takes it: a number as itself, a name unquoted.
fn debuginfo(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(name) => name.clone(),
        other => other.to_string(),
    }
}

impl RustPlan {
    fn display(&self, path: &StorePath) -> String {
        self.dir.display(path)
    }

    /// the output family a unit builds in: a path package's compiles keep incremental state.
    fn family(&self, recipe: &Recipe) -> RustFamily {
        match &recipe.what {
            What::Compile(_) if self.packages[recipe.pkg].incremental => RustFamily::DevIncremental,
            What::Compile(_) | What::Unpack { .. } | What::RunBuildScript { .. } | What::Node => {
                RustFamily::Dev
            }
        }
    }

    /// the key of the incremental session `unit` keeps, from the action made of its inputs'
    /// outputs. it's none for a unit that keeps no session.
    pub(crate) fn session_key(
        &self,
        unit: usize,
        inputs: &[StorePath],
        action: &Action,
        on_disk: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<SessionKey> {
        let recipe = &self.recipes[unit];
        let family = self.family(recipe);
        let (RustFamily::DevIncremental, What::Compile(compiled)) = (family, &recipe.what) else {
            return None;
        };
        // each input by its unit's name, and the package's source as one name, so a new output or
        // an edit leaves the key as it was. a build script's run is keyed by the flags it gives
        // rustc, its path written as one name, so a rerun that gives the same ones keeps the
        // session, as Cargo's does. the variables it sets are `suits`' to compare.
        let mut names: HashMap<&str, String> = HashMap::new();
        let mut cfgs = None;
        for (role, input) in recipe.roles.iter().zip(inputs) {
            names.insert(input.hash_part(), format!("<{}>", input.store_name()));
            if matches!(role, Role::OwnRun) {
                cfgs = Some(run_flags(&on_disk(input))?);
            }
        }
        if let PkgSource::Store { path, .. } = &self.packages[recipe.pkg].source {
            names.insert(path.hash_part(), "<source>".to_owned());
        }
        let named = |text: &str| self.named(text, &names);
        let args = action.args("/out");
        let rustc = args.iter().position(|arg| arg == SEPARATOR)? + 1;
        let flags = args[rustc..].iter().map(|arg| named(arg)).collect();
        let env = action
            .environment(&self.dir, "/out", 1)
            .into_iter()
            .map(|(name, value)| (name, named(&value)))
            .collect();
        let mut features = compiled.features.clone();
        features.sort_unstable();
        let toolchain = [
            Some(&self.toolchain.rustc),
            Some(&self.toolchain.cc),
            Some(&self.toolchain.bintools),
            self.toolchain.lld.as_ref(),
            Some(&self.toolchain.builder),
        ]
        .into_iter()
        .flatten()
        .map(|path| self.display(path))
        .collect();
        Some(SessionKey {
            family,
            toolchain,
            target: self.host.triple.clone(),
            flags,
            features,
            cfgs,
            env,
        })
    }

    /// `text` with every store path whose hash `names` holds written as that name, in one pass.
    /// the path's whole base name goes, so a unit's new output reads as the old one did.
    fn named(&self, text: &str, names: &HashMap<&str, String>) -> String {
        self.rewrite_paths(text, |hash, _| names.get(hash).cloned())
    }

    /// `text` with every source's and test-run binary's store path written as its name alone,
    /// whatever its hash. so one package's source, or one binary, reads the same before and after
    /// an edit.
    fn hashless(&self, text: &str) -> String {
        self.rewrite_paths(text, |_, name| {
            self.path_names
                .contains(name)
                .then(|| format!("{}/{name}", self.dir.as_str()))
        })
    }

    /// `text` with each store path, by its hash and its name, written as `rewrite` says, where it
    /// says anything, in one pass.
    fn rewrite_paths(&self, text: &str, rewrite: impl Fn(&str, &str) -> Option<String>) -> String {
        let prefix = format!("{}/", self.dir.as_str());
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find(&prefix) {
            let after = &rest[at + prefix.len()..];
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || "+-._?=".contains(c)))
                .unwrap_or(after.len());
            let rewritten = after
                .get(..end)
                .and_then(|base| base.split_once('-'))
                .filter(|(hash, _)| hash.len() == 32)
                .and_then(|(hash, name)| rewrite(hash, name));
            match rewritten {
                Some(rewritten) => {
                    out.push_str(&rest[..at]);
                    out.push_str(&rewritten);
                    rest = &after[end..];
                }
                None => {
                    out.push_str(&rest[..at + prefix.len()]);
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// the package's directory in the store, given the unit's inputs.
    fn source_dir(&self, recipe: &Recipe, inputs: &[StorePath]) -> String {
        match &self.packages[recipe.pkg].source {
            PkgSource::Store { path, rel, .. } if rel.is_empty() => self.display(path),
            PkgSource::Store { path, rel, .. } => format!("{}/{rel}", self.display(path)),
            PkgSource::Unit(_) => {
                let at = recipe
                    .roles
                    .iter()
                    .position(|role| matches!(role, Role::Source))
                    .expect("a registry crate's units read its unpacking");
                self.display(&inputs[at])
            }
        }
    }

    /// the root of what was added for the package, which for a package with files from outside
    /// its directory is above it, and the package's place inside it.
    fn source_root(&self, recipe: &Recipe, inputs: &[StorePath]) -> (String, String) {
        match &self.packages[recipe.pkg].source {
            PkgSource::Store { path, rel, .. } => (self.display(path), rel.clone()),
            PkgSource::Unit(_) => (self.source_dir(recipe, inputs), String::new()),
        }
    }

    /// the path rustc's paths are remapped from, the root of what was added, and the place
    /// relative to the workspace's root they're remapped to.
    fn remap(&self, recipe: &Recipe, inputs: &[StorePath]) -> (String, String) {
        let pkg = &self.packages[recipe.pkg];
        match &pkg.source {
            PkgSource::Store { path, rel, .. } => {
                let up = if rel.is_empty() {
                    0
                } else {
                    rel.split('/').count()
                };
                let mut to = pkg.remap.clone();
                for _ in 0..up {
                    to = match to.rsplit_once('/') {
                        Some((parent, _)) => parent.to_owned(),
                        None if to == "." || to.is_empty() => "..".to_owned(),
                        None => ".".to_owned(),
                    };
                }
                (self.display(path), to)
            }
            PkgSource::Unit(_) => (self.source_dir(recipe, inputs), pkg.remap.clone()),
        }
    }

    /// what Cargo gives every compile and build script of a package: its CARGO_PKG_ variables
    /// and where its manifest is.
    fn package_env(&self, recipe: &Recipe, source: &str) -> BTreeMap<String, String> {
        let mut env: BTreeMap<String, String> =
            self.packages[recipe.pkg].env.iter().cloned().collect();
        env.insert("CARGO_MANIFEST_DIR".to_owned(), source.to_owned());
        env.insert(
            "CARGO_MANIFEST_PATH".to_owned(),
            format!("{source}/Cargo.toml"),
        );
        env
    }

    fn make(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, RustError> {
        let recipe = &self.recipes[unit];
        let name = StoreName::new(self.units[unit].name.clone())
            .map_err(|e| RustError::Store(e.to_string()))?;
        let family = Family::new(self.family(recipe).as_str())
            .expect("a Rust family's name is a family name");
        let system = self.toolchain.system.clone();
        let action = match &recipe.what {
            What::Unpack { file } => unpack(&self.toolchain, &self.dir, name, family, file)?,
            What::Node => {
                return Err(RustError::Workspace(format!(
                    "{name} is a node, which the engine writes and nothing runs"
                )));
            }
            What::RunBuildScript { features, profile } => {
                let mut script = None;
                let mut deps = Vec::new();
                for (role, input) in recipe.roles.iter().zip(inputs) {
                    match role {
                        Role::Script => script = Some(input),
                        Role::Links(links) => deps.push((links.clone(), self.display(input))),
                        _ => {}
                    }
                }
                let script = script.expect("a build script run reads its build script");
                let command = Command::RunBuildScript(RunBuildScript { deps });
                let mut action = Action::new(
                    name,
                    family,
                    Work::Compile,
                    Writes::Directory,
                    system,
                    builder(&self.toolchain),
                    self.toolchain.witness.clone(),
                );
                for arg in command.args() {
                    action = action.arg(Template::text(arg));
                }
                action = action.arg(SEPARATOR).arg(Template::text(format!(
                    "{}/build_script_build",
                    self.display(script)
                )));
                let env = self.build_script_env(recipe, inputs, features, profile);
                for (variable, value) in env {
                    action = action.env(variable, Template::text(value))?;
                }
                action
                    .input(self.toolchain.rustc.clone())
                    .input(self.toolchain.cc.clone())
                    .input(self.toolchain.bintools.clone())
            }
            What::Compile(compiled) => {
                let work = if links(compiled.kind) {
                    Work::Link
                } else {
                    Work::Compile
                };
                let action = Action::new(
                    name,
                    family,
                    work,
                    Writes::Directory,
                    system,
                    builder(&self.toolchain),
                    self.toolchain.witness.clone(),
                );
                self.compile(action, recipe, inputs, compiled)?
            }
        };
        // a source added by content is an input of every unit of its package, as an unpacked
        // registry crate is through its unit.
        let action = match &self.packages[recipe.pkg].source {
            PkgSource::Store { path, .. } => action.input(path.clone()),
            PkgSource::Unit(_) => action,
        };
        Ok(inputs
            .iter()
            .fold(action, |action, input| action.input(input.clone())))
    }

    /// a rustc compile under the builder: `action` is the builder, given nothing yet.
    fn compile(
        &self,
        mut action: Action,
        recipe: &Recipe,
        inputs: &[StorePath],
        compiled: &Compiled,
    ) -> Result<Action, RustError> {
        let Compiled {
            target,
            kind,
            stage,
            features,
            profile,
            metadata,
        } = compiled;
        let kind = *kind;
        let pkg = &self.packages[recipe.pkg];
        let source = self.source_dir(recipe, inputs);
        let mut build_script = None;
        let mut link_search = Vec::new();
        for (role, input) in recipe.roles.iter().zip(inputs) {
            match role {
                Role::OwnRun if kind != Kind::BuildScript => {
                    build_script = Some(self.display(input));
                }
                Role::LinkSearch => link_search.push(self.display(input)),
                _ => {}
            }
        }
        let (from, to) = self.remap(recipe, inputs);
        // on Linux rustc reads the source through a link the builder makes in its working
        // directory, the same path under either executor and after every edit. an incremental
        // session needs that to be kept, since rustc 1.99.0 and 1.100.0 hash
        // `--remap-path-prefix`'s absolute source side into the session's options
        // (`rustc_session/src/options.rs`).
        let (link, from, read_from) = if self.fixed_paths {
            let (root, rel) = self.source_root(recipe, inputs);
            let linked = format!("{BUILD_DIR}/{SOURCE}");
            let read = if rel.is_empty() {
                linked.clone()
            } else {
                format!("{linked}/{rel}")
            };
            (Some(root), linked, read)
        } else {
            (None, from, source.clone())
        };
        // each direct library, named for its unit, as the builder names each one their nodes
        // reach. rustc 1.99.0 and 1.100.0 hash every dependency's path into each codegen unit of
        // a crate that links (`used_crate_source`, read in `rustc_codegen_ssa/src/base.rs`), after
        // canonicalizing a crate's location (`rustc_metadata/src/locator.rs`). so a rebuilt
        // library at a new store path, or a link to it, would make every one of them again.
        let named: Vec<(StoreName, &StorePath, String)> = recipe
            .roles
            .iter()
            .zip(inputs)
            .filter(|(role, _)| matches!(role, Role::Library { .. }))
            .map(|(_, input)| {
                let unit = input.store_name();
                let at = shikumi_action::named_path(&self.dir, unit.as_str());
                (unit, input, at)
            })
            .collect();
        let nodes = recipe
            .roles
            .iter()
            .zip(inputs)
            .filter(|(role, _)| matches!(role, Role::Node))
            .map(|(_, input)| self.display(input))
            .collect();
        let command = Command::Compile(Box::new(Compile {
            stage: *stage,
            kind,
            target: target.name.clone(),
            build_script,
            link_search,
            work: BUILD_DIR.to_owned(),
            source: link,
            incremental: pkg.incremental.then(incremental_dir),
            libraries: named
                .iter()
                .map(|(_, input, at)| (at.clone(), self.display(input)))
                .collect(),
            nodes,
            rpath: links(kind)
                .then(|| self.toolchain.link_rpath.clone())
                .flatten()
                .map(|mut rpath| {
                    // a host target's test links std dynamically, as `prefer-dynamic` below has it,
                    // so it runs only where it finds the sysroot's shared std. Cargo 1.99.0 and
                    // 1.100.0 put that directory on the library path of every program they run,
                    // outside `-Zbuild-std` (`fill_env`, src/compiler/compilation.rs). a test
                    // Shikumi built runs outside Cargo, so the link names it. the proc macro's own
                    // library is loaded by a rustc that has std already.
                    if target.for_host && kind == Kind::Test {
                        rpath.dirs.push(format!(
                            "{}/lib/rustlib/{}/lib",
                            self.dir.display(&self.toolchain.rustc),
                            self.host.triple
                        ));
                    }
                    rpath
                }),
        }));
        let on = |set: bool| if set { "on" } else { "off" };
        let mut args = command.args();
        args.extend([
            SEPARATOR.to_owned(),
            self.toolchain.rustc_program(&self.dir),
            "--crate-name".to_owned(),
            target.crate_name.clone(),
            format!("--edition={}", target.edition),
            format!("{read_from}/{}", target.root),
        ]);
        let shape: &[&str] = match kind {
            Kind::Lib => &["--crate-type=lib", "--emit=dep-info,metadata,link"],
            Kind::ProcMacro => &["--crate-type=proc-macro", "--emit=dep-info,link"],
            Kind::Bin | Kind::BuildScript => &["--crate-type=bin", "--emit=dep-info,link"],
            Kind::Test if target.harness => &["--test", "--emit=dep-info,link"],
            // a test without the harness is a program with its own `main`, which rustc builds as a
            // binary with no crate type named, as Cargo 1.99.0's and 1.100.0's `build_base_args`
            // name none for any test (src/compiler/mod.rs).
            Kind::Test => &["--emit=dep-info,link"],
        };
        args.extend(shape.iter().map(|arg| (*arg).to_owned()));
        args.extend([
            "--error-format=json".to_owned(),
            "--json=artifacts".to_owned(),
            format!("-Copt-level={}", profile.opt_level),
            format!("-Cdebuginfo={}", debuginfo(&profile.debuginfo)),
            format!("-Cdebug-assertions={}", on(profile.debug_assertions)),
            format!("-Coverflow-checks={}", on(profile.overflow_checks)),
        ]);
        // what Cargo 1.99.0's and 1.100.0's `build_base_args` (src/compiler/mod.rs) give a unit
        // beside the settings above. that's `prefer-dynamic` to a target built for the host that
        // isn't a build script, and the profile's codegen units where it sets them, as
        // `[profile.dev.package."*"]` does.
        if target.for_host && kind != Kind::BuildScript {
            args.push("-Cprefer-dynamic".to_owned());
        }
        if let Some(units) = profile.codegen_units {
            args.push(format!("-Ccodegen-units={units}"));
        }
        // the harness sets `cfg(test)` itself. a test without it gets the cfg from Cargo, after
        // the codegen options.
        if kind == Kind::Test && !target.harness {
            args.extend(["--cfg".to_owned(), "test".to_owned()]);
        }
        args.extend([
            "-Cembed-bitcode=no".to_owned(),
            format!("-Cmetadata={}", &metadata[..crate::crate_id::METADATA_LEN]),
            format!("--remap-path-prefix={from}={to}"),
            "--remap-path-scope=all".to_owned(),
        ]);
        // after the codegen options and before the cfgs, where Cargo 1.99.0 and 1.100.0 put them
        // (`build_base_args` in `src/compiler/mod.rs`), since rustc takes the last of the lint
        // flags that name a lint.
        args.extend(pkg.manifest.lints.iter().cloned());
        for feature in features {
            args.push("--cfg".to_owned());
            args.push(format!("feature=\"{feature}\""));
        }
        let declared: Vec<String> = pkg.declared.iter().map(|f| format!("\"{f}\"")).collect();
        args.extend([
            "--check-cfg".to_owned(),
            "cfg(docsrs,test)".to_owned(),
            "--check-cfg".to_owned(),
            format!("cfg(feature, values({}))", declared.join(", ")),
        ]);
        if !pkg.member {
            args.extend(["--cap-lints".to_owned(), "allow".to_owned()]);
        }
        // Cargo names the compiler's own crate for every unit of a proc macro's package, its
        // tests included, whatever the edition.
        if kind != Kind::BuildScript && self.is_proc_macro_package(recipe.pkg) {
            args.extend(["--extern".to_owned(), "proc_macro".to_owned()]);
        }
        let mut env = self.package_env(recipe, &source);
        for (role, input) in recipe.roles.iter().zip(inputs) {
            let at = self.display(input);
            match role {
                Role::Library { file, direct } => {
                    let at = shikumi_action::named_path(&self.dir, input.store_name().as_str());
                    args.push("--extern".to_owned());
                    args.push(format!("{direct}={at}/{file}"));
                }
                Role::Bin(bin) => {
                    env.insert(
                        format!("CARGO_BIN_EXE_{bin}"),
                        format!("{at}/{}", crate::unit_graph::crate_name(bin)),
                    );
                }
                _ => {}
            }
        }
        if links(kind) {
            args.extend(link_args(&self.toolchain, &self.dir));
            action = action
                .input(self.toolchain.cc.clone())
                .input(self.toolchain.bintools.clone());
            if let Some(lld) = &self.toolchain.lld {
                action = action.input(lld.clone());
            }
        }
        // last, as Cargo 1.99.0 and 1.100.0 give a unit its rustflags after every argument of its
        // own (`src/compiler/mod.rs`, `rustc`), so a flag there wins where rustc takes the last.
        args.extend(self.host.rustflags.iter().cloned());
        env.insert("CARGO_CRATE_NAME".to_owned(), target.crate_name.clone());
        if pkg.member {
            env.insert("CARGO_PRIMARY_PACKAGE".to_owned(), "1".to_owned());
        }
        if target.executable {
            env.insert("CARGO_BIN_NAME".to_owned(), target.name.clone());
        }
        for (unit, input, _) in named {
            action = action.named(unit.as_str(), input.clone())?;
        }
        for arg in args {
            action = action.arg(Template::text(arg));
        }
        for (variable, value) in env {
            action = action.env(variable, Template::text(value))?;
        }
        Ok(action.input(self.toolchain.rustc.clone()))
    }

    fn is_proc_macro_package(&self, pkg: usize) -> bool {
        self.crates
            .iter()
            .any(|krate| krate.pkg == pkg && krate.proc_macro.is_some())
    }

    /// what Cargo gives a build script it runs (Cargo 1.99.0 and 1.100.0 `build_work`,
    /// `src/compiler/custom_build.rs`), with `OUT_DIR` and the `DEP_` variables left to the
    /// builder, which knows where they are.
    fn build_script_env(
        &self,
        recipe: &Recipe,
        inputs: &[StorePath],
        features: &[String],
        profile: &Profile,
    ) -> BTreeMap<String, String> {
        let pkg = &self.packages[recipe.pkg];
        let source = self.source_dir(recipe, inputs);
        let mut env = self.package_env(recipe, &source);
        // the jobserver the builder hands the script bounds its parallelism. this only names a
        // count, which the derivation fixes, so a machine's core count never reaches the bytes.
        env.insert("NUM_JOBS".to_owned(), "1".to_owned());
        env.insert("TARGET".to_owned(), self.host.triple.clone());
        env.insert("HOST".to_owned(), self.host.triple.clone());
        env.insert("OPT_LEVEL".to_owned(), profile.opt_level.clone());
        env.insert(
            "DEBUG".to_owned(),
            (debuginfo(&profile.debuginfo) != "0").to_string(),
        );
        env.insert("PROFILE".to_owned(), "debug".to_owned());
        env.extend(
            profile
                .trim_paths_env()
                .into_iter()
                .map(|(variable, value)| (variable.to_owned(), value.to_owned())),
        );
        // the one build time, which the C compiler a script runs reads for `__DATE__` and
        // `__TIME__`. under Cargo those are the wall clock, and the script's output differs on
        // every build.
        env.insert(
            shikumi_action::builder::BUILD_TIME_VARIABLE.to_owned(),
            shikumi_action::builder::BUILD_TIME.to_string(),
        );
        env.insert("RUSTC".to_owned(), self.toolchain.rustc_program(&self.dir));
        // the flags its package's units take, as Cargo 1.99.0 and 1.100.0 tell a script
        // (`src/compiler/custom_build.rs`).
        env.insert(
            "CARGO_ENCODED_RUSTFLAGS".to_owned(),
            self.host.rustflags.join("\x1f"),
        );
        env.insert(
            "PATH".to_owned(),
            format!(
                "{}/bin:{}/bin",
                self.display(&self.toolchain.cc),
                self.display(&self.toolchain.bintools)
            ),
        );
        if let Some(links) = &pkg.links {
            env.insert("CARGO_MANIFEST_LINKS".to_owned(), links.clone());
        }
        for feature in features {
            env.insert(
                format!("CARGO_FEATURE_{}", shikumi_rust_builder::envify(feature)),
                "1".to_owned(),
            );
        }
        let mut cfg: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, value) in &self.host.cfg {
            if name != "debug_assertions" {
                cfg.entry(name.clone()).or_default().extend(value.clone());
            }
        }
        if profile.debug_assertions {
            cfg.insert("debug_assertions".to_owned(), Vec::new());
        }
        cfg.insert("feature".to_owned(), features.to_vec());
        for (name, values) in cfg {
            env.insert(
                format!("CARGO_CFG_{}", shikumi_rust_builder::envify(&name)),
                values.join(","),
            );
        }
        env
    }
}

/// what rustc is told to link with: the toolchain's C compiler, and lld through it where the
/// toolchain has lld. gcc 16.2's collect2 runs the `ld.lld` that `-fuse-ld=lld` names from the
/// directories `-B` gives before `PATH` (`gcc/collect2.cc`). why lld is in
/// docs/architecture/rust-backend.md, under Linking.
fn link_args(toolchain: &Toolchain, dir: &StoreDir) -> Vec<String> {
    let mut args = vec![format!("-Clinker={}", toolchain.cc_program(dir))];
    if let Some(lld) = &toolchain.lld {
        args.push("-Clink-arg=-fuse-ld=lld".to_owned());
        args.push(format!("-Clink-arg=-B{}/bin", dir.display(lld)));
        args.extend(toolchain.link_args.iter().cloned());
    }
    args
}

/// the reach node a unit with `roles` is, given its inputs' outputs in `dir`: its file, and the
/// paths that file names, each by the role that names it.
fn reach_node(
    dir: &StoreDir,
    roles: &[Role],
    inputs: &[StorePath],
) -> Result<shikumi_engine::Node, String> {
    let (mut node, mut written) = (shikumi_engine::Node::default(), Node::default());
    for (role, input) in roles.iter().zip(inputs) {
        match role {
            Role::Reached => {
                let unit = input.store_name();
                written.libraries.push((
                    shikumi_action::named_path(dir, unit.as_str()),
                    dir.display(input),
                ));
                node.named.push((unit.as_str().to_owned(), input.clone()));
            }
            Role::LinkSearch => {
                written.searched.push(dir.display(input));
                node.others.push(input.clone());
            }
            Role::Node => {
                written.nodes.push(dir.display(input));
                node.nodes.push(input.clone());
            }
            Role::Source
            | Role::OwnRun
            | Role::Script
            | Role::Links(_)
            | Role::Library { .. }
            | Role::Bin(_) => {}
        }
    }
    node.text = written.render()?;
    Ok(node)
}

#[cfg(test)]
mod tests {
    // every step the builder names on its line comes back as a part of its own, so no step of the
    // builder's is missing from a trace or folded into another's.
    #[test]
    fn every_builder_step_is_a_part_of_its_own() {
        use shikumi_rust_builder::{BuilderStep, TOOL_RAN};
        let steps: String = BuilderStep::ALL
            .iter()
            .enumerate()
            .map(|(at, step)| format!(" {}={}", step.name(), at + 10))
            .collect();
        let run = super::tool_run(&format!("{TOOL_RAN} 1 2{steps}")).expect("the line reads back");
        let parts: std::collections::BTreeSet<_> =
            run.steps.iter().map(|(part, _)| *part).collect();
        assert_eq!(run.steps.len(), BuilderStep::ALL.len());
        assert_eq!(
            parts.len(),
            BuilderStep::ALL.len(),
            "two steps share a part"
        );
    }

    use super::*;

    // a link takes the further arguments the toolchain's probe recorded, and a toolchain that
    // recorded none links without them.
    #[test]
    fn a_link_takes_the_arguments_its_toolchain_recorded_and_only_those() {
        let dir = StoreDir::default();
        let root = std::env::var_os(crate::TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let mut toolchain = Toolchain::from_links(Path::new(&root), &dir).unwrap();
        if toolchain.lld.is_none() {
            return;
        }
        let flag = "-Clink-self-contained=-linker".to_owned();
        toolchain.link_args = vec![flag.clone()];
        assert!(link_args(&toolchain, &dir).contains(&flag));
        toolchain.link_args = Vec::new();
        assert!(!link_args(&toolchain, &dir).contains(&flag));
    }

    /// a store of its own, in `root`, holding the real toolchain's builder and a stand-in tar
    /// whose shell body is `body`, run by the test busybox, which `$BUSYBOX` names in it.
    fn unpack_store(root: &Path, body: &str) -> (StoreDir, Toolchain, StorePath) {
        use std::os::unix::fs::PermissionsExt;
        let variable = std::env::var_os(crate::TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let busybox = std::env::var("SHIKUMI_TEST_BUSYBOX")
            .expect("SHIKUMI_TEST_BUSYBOX isn't set; run the tests in `nix develop`");
        let real = Toolchain::from_links(Path::new(&variable), &StoreDir::default()).unwrap();
        let dir = StoreDir::new(root.to_str().unwrap()).unwrap();
        let path = |name: &str| StorePath::from_base_name(&format!("{}-{name}", "0".repeat(32)));
        let (builder, tar, gzip, file) = (
            path("builder").unwrap(),
            path("tar").unwrap(),
            path("gzip").unwrap(),
            path("a.crate").unwrap(),
        );
        std::os::unix::fs::symlink(
            StoreDir::default().display(&real.builder),
            root.join(builder.base_name()),
        )
        .unwrap();
        let bin = root.join(tar.base_name()).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(root.join(gzip.base_name()).join("bin")).unwrap();
        std::fs::write(root.join(file.base_name()), "").unwrap();
        let script = format!("#!{busybox} sh\nBUSYBOX={busybox}\n{body}\n");
        std::fs::write(bin.join("tar"), script).unwrap();
        std::fs::set_permissions(bin.join("tar"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let toolchain = Toolchain {
            builder,
            tar,
            gzip,
            ..real
        };
        (dir, toolchain, file)
    }

    /// runs the unpack action as a daemon runs a derivation's builder, with its stdout and stderr
    /// on one pipe, and says what it wrote, how long the pipe stayed open, and how it exited.
    fn run_unpack(body: &str) -> (String, std::time::Duration, std::process::ExitStatus) {
        use std::io::Read;
        use std::os::unix::process::CommandExt;
        let root = tempfile::tempdir().unwrap();
        let (dir, toolchain, file) = unpack_store(root.path(), body);
        let name = StoreName::new("a-0.1.0-unpack").unwrap();
        let family = Family::new(RustFamily::Dev.as_str()).unwrap();
        let action = unpack(&toolchain, &dir, name, family, &file).unwrap();
        let out = root.path().join("out");
        let out = out.to_str().unwrap();
        let (mut reader, writer) = std::io::pipe().unwrap();
        let started = std::time::Instant::now();
        let mut child = std::process::Command::new(action.program().absolute(&dir))
            .arg0(action.program().arg0())
            .args(action.args(out))
            .env_clear()
            .envs(action.environment(&dir, out, 1))
            .stdin(std::process::Stdio::null())
            .stdout(writer.try_clone().unwrap())
            .stderr(writer)
            .spawn()
            .unwrap();
        let mut said = String::new();
        reader.read_to_string(&mut said).unwrap();
        let open = started.elapsed();
        (said, open, child.wait().unwrap())
    }

    // an unpack runs no tool of the build's, so its trace times it as an unpack, Shikumi's own
    // work, and never as a compile, whose span the critical path splits into a tool's run and the
    // work around it and, with no tool said, can't read at all.
    #[test]
    fn an_unpack_is_timed_as_an_unpack() {
        let root = tempfile::tempdir().unwrap();
        let (dir, toolchain, file) = unpack_store(root.path(), "exit 0");
        let name = StoreName::new("a-0.1.0-src").unwrap();
        let family = Family::new(RustFamily::Dev.as_str()).unwrap();
        let action = unpack(&toolchain, &dir, name, family, &file).unwrap();
        assert_eq!(action.work().step(), shikumi_trace::Step::Unpack);
    }

    // an unpack runs tar under the builder's `Command::Wait`, which says why. the stand-in closes
    // its output half a second before it exits: the log has to stay open until then, with
    // everything tar wrote in it.
    #[test]
    fn an_unpack_s_log_stays_open_until_tar_has_exited() {
        let (said, open, status) = run_unpack(
            "echo unpacked; echo warned >&2; exec 1>&- 2>&-; $BUSYBOX sleep 0.5; exit 0",
        );
        assert!(
            open >= std::time::Duration::from_millis(500),
            "the log closed after {open:?}, while tar was still running; it said {said:?} and \
             ended {status:?}"
        );
        assert!(status.success(), "{status:?}");
        assert!(
            said.contains("unpacked") && said.contains("warned"),
            "{said:?}"
        );
    }

    // a tar killed by a signal is a failed unpack that says which signal, and a tar that fails
    // gives its own exit code.
    #[test]
    fn an_unpack_says_how_tar_ended() {
        use std::os::unix::process::ExitStatusExt;
        let (said, _, status) = run_unpack("kill -9 $$");
        assert_eq!(
            status.signal(),
            None,
            "the builder itself was killed: {status:?}"
        );
        assert!(!status.success());
        assert!(said.contains("signal 9"), "{said:?}");
        let (_, _, status) = run_unpack("exit 3");
        assert_eq!(status.code(), Some(3));
    }

    // a store directory may hold a space, which no node's line can carry. a unit whose node
    // would name such a path is refused as a plan the store can't take, not a panic.
    #[test]
    fn a_node_in_a_store_directory_with_a_space_is_refused() {
        let dir = StoreDir::new("/tmp/a store").unwrap();
        let library = StorePath::from_base_name(&format!("{}-a-lib", "0".repeat(32))).unwrap();
        let refused = reach_node(&dir, &[Role::Reached], &[library])
            .expect_err("a node naming a path with a space was written");
        assert!(refused.contains("whitespace"), "{refused}");
    }

    // lld links on every core, so a link that came out other bytes with another thread count would
    // make a test harness's store path depend on the machine that built it. the same executable,
    // linked on one thread and on several, comes out byte for byte the same.
    #[test]
    fn an_executable_links_to_the_same_bytes_on_one_thread_and_on_several() {
        let variable = std::env::var_os(crate::TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let dir = StoreDir::default();
        let toolchain = Toolchain::from_links(Path::new(&variable), &dir).unwrap();
        if toolchain.lld.is_none() {
            return;
        }
        let work = tempfile::tempdir().unwrap();
        let source = work.path().join("main.rs");
        let mut text = String::new();
        for n in 0..400 {
            text.push_str(&format!(
                "#[inline(never)] pub fn f{n}(x: &[u64]) -> String {{ format!(\"{n}{{:?}}\", x) }}\n"
            ));
        }
        text.push_str("fn main() { let v = vec![1u64, 2, 3];");
        for n in 0..400 {
            text.push_str(&format!(" println!(\"{{}}\", f{n}(&v));"));
        }
        text.push_str(" }\n");
        std::fs::write(&source, text).unwrap();
        // several threads whatever the machine has: what's held is that more than one gives the
        // bytes one does.
        let cores = 8;
        let link = |threads: usize| {
            let out = work.path().join(format!("main-{threads}"));
            let status = std::process::Command::new(toolchain.rustc_program(&dir))
                .args(link_args(&toolchain, &dir))
                .arg(format!("-Clink-arg=-Wl,--threads={threads}"))
                .args(["-Cdebuginfo=2", "--edition=2024", "-o"])
                .arg(&out)
                .arg(&source)
                .status()
                .unwrap();
            assert!(status.success(), "linking on {threads} threads failed");
            std::fs::read(out).unwrap()
        };
        assert!(
            link(1) == link(cores),
            "lld gave other bytes on {cores} threads than on one"
        );
    }

    // a daemon that doesn't sandbox gives each derivation a directory of its own, so a crate's
    // metadata unit and its full compile run in two. rustc hashes its working directory into a
    // crate, and a program that reads both refuses a pair that disagree.
    #[test]
    fn a_crate_built_in_two_directories_is_one_crate() {
        let variable = std::env::var_os(crate::TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let dir = StoreDir::default();
        let toolchain = Toolchain::from_links(Path::new(&variable), &dir).unwrap();
        let work = tempfile::tempdir().unwrap();
        let built = |name: &str| {
            let cwd = work.path().join(name);
            std::fs::create_dir_all(cwd.join("source")).unwrap();
            std::fs::write(cwd.join("source/lib.rs"), "pub fn a() -> u64 { 41 }\n").unwrap();
            let compile = Compile {
                stage: Stage::Full,
                kind: Kind::Lib,
                target: "a".to_owned(),
                work: BUILD_DIR.to_owned(),
                build_script: None,
                link_search: Vec::new(),
                source: None,
                incremental: Some(incremental_dir()),
                libraries: Vec::new(),
                nodes: Vec::new(),
                rpath: None,
            };
            let args = [
                format!("{BUILD_DIR}/source/lib.rs"),
                "--crate-name=a".to_owned(),
                "--crate-type=lib".to_owned(),
                "--emit=metadata,link".to_owned(),
                format!("--remap-path-prefix={BUILD_DIR}/source=."),
                "--remap-path-scope=all".to_owned(),
            ];
            let (compile, args) = compile.moved(args.into(), cwd.to_str().unwrap());
            let session = compile.incremental.unwrap();
            let status = std::process::Command::new(toolchain.rustc_program(&dir))
                .args(args)
                .arg(format!("-Cincremental={session}"))
                .current_dir(&cwd)
                .status()
                .unwrap();
            assert!(status.success(), "the build in {name} failed");
            std::fs::read(cwd.join("liba.rmeta")).unwrap()
        };
        assert!(
            built("one") == built("other"),
            "the crate's metadata names the directory it was built in"
        );
    }

    // lld's wrapper starts a `realpath -s` for every `-L` directory of every link. a link no build
    // script names a library for takes the toolchain's rpath from Shikumi instead, so it starts
    // none, and comes out byte for byte what the wrapper's search made: a proc-macro, which links
    // as a shared object, and a test binary.
    #[test]
    fn a_link_no_script_names_a_library_for_starts_no_realpath_and_keeps_its_bytes() {
        let variable = std::env::var_os(crate::TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let dir = StoreDir::default();
        let toolchain = Toolchain::from_links(Path::new(&variable), &dir).unwrap();
        if toolchain.lld.is_none() {
            return;
        }
        let rpath = toolchain
            .link_rpath
            .clone()
            .expect("the toolchain has no link-rpath beside its lld; build it from this tree");
        let work = tempfile::tempdir().unwrap();
        let log = work.path().join("realpath.log");
        // the wrapper sets its own PATH, so a realpath ahead of it on ours would never run. bash
        // reads BASH_ENV before it runs a script, the wrapper's included, and a function shadows
        // the program it's named for.
        let counting = work.path().join("count.sh");
        std::fs::write(
            &counting,
            format!(
                "realpath() {{ echo >> '{}'; command realpath \"$@\"; }}\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::write(
            work.path().join("m.rs"),
            "extern crate proc_macro;\n#[proc_macro]\n\
             pub fn m(t: proc_macro::TokenStream) -> proc_macro::TokenStream { t }\n",
        )
        .unwrap();
        std::fs::write(
            work.path().join("t.rs"),
            "#[test]\nfn adds() { assert_eq!(1 + 1, 2); }\n",
        )
        .unwrap();
        let link = |shape: &[&str], source: &str, out: &str, given: bool| {
            std::fs::write(&log, "").unwrap();
            let out = work.path().join(out);
            let mut command = std::process::Command::new(toolchain.rustc_program(&dir));
            // a link runs with its action's environment and nothing of the test's: a dev shell's
            // NIX_LDFLAGS carries an rpath the wrapper keeps with its search on and drops with
            // it off, which no action sets.
            command
                .env_clear()
                .env("BASH_ENV", &counting)
                .args(link_args(&toolchain, &dir))
                .args(shape)
                .args(["--edition=2024", "-o"])
                .arg(&out)
                .arg(work.path().join(source));
            if given {
                rpath.give(&mut command);
            }
            assert!(
                command.status().unwrap().success(),
                "linking {source} failed"
            );
            let starts = std::fs::read_to_string(&log).unwrap().lines().count();
            (std::fs::read(out).unwrap(), starts)
        };
        for (shape, source) in [
            (&["--crate-type=proc-macro"][..], "m.rs"),
            (&["--test"][..], "t.rs"),
        ] {
            let (searched, searched_starts) = link(shape, source, "searched", false);
            let (given, given_starts) = link(shape, source, "given", true);
            assert!(
                searched_starts > 0,
                "the wrapper's search started no realpath for {source}"
            );
            assert_eq!(
                given_starts, 0,
                "a link of {source} given its rpath still started realpath"
            );
            assert!(
                searched == given,
                "{source} linked to other bytes given the toolchain's rpath than the wrapper's search made"
            );
        }
    }

    fn key() -> SessionKey {
        SessionKey {
            family: RustFamily::DevIncremental,
            toolchain: vec!["/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-rustc".to_owned()],
            target: "x86_64-unknown-linux-gnu".to_owned(),
            flags: vec!["-Copt-level=0".to_owned()],
            features: vec!["std".to_owned()],
            cfgs: Some("/nix/store/1mdqa9w1p6cmli6976v4wi0sw9r4p5pr-run".to_owned()),
            env: vec![("CARGO_PKG_NAME".to_owned(), "a".to_owned())],
        }
    }

    /// whether changing one field of the key changes its digest: a field left out of the digest
    /// would let a session from a compile that differs in it be seeded.
    fn changes(change: impl FnOnce(&mut SessionKey)) -> bool {
        let mut other = key();
        change(&mut other);
        other.digest() != key().digest()
    }

    #[test]
    fn a_session_isnt_seeded_across_a_toolchain_change() {
        assert!(changes(|key| key.toolchain[0].push('x')));
    }

    #[test]
    fn a_session_isnt_seeded_across_a_target_change() {
        assert!(changes(
            |key| key.target = "aarch64-unknown-linux-gnu".to_owned()
        ));
    }

    #[test]
    fn a_session_isnt_seeded_across_a_flag_change() {
        assert!(changes(|key| key.flags[0] = "-Copt-level=1".to_owned()));
    }

    #[test]
    fn a_session_isnt_seeded_across_a_feature_change() {
        assert!(changes(|key| key.features.push("serde".to_owned())));
    }

    #[test]
    fn a_session_isnt_seeded_across_a_family_change() {
        assert!(changes(|key| key.family = RustFamily::Dev));
    }

    #[test]
    fn a_session_isnt_seeded_across_a_build_script_s_cfgs_or_the_environment() {
        assert!(changes(|key| key.cfgs = None));
        assert!(changes(|key| key.env[0].0 = "CARGO_PKG_VERSION".to_owned()));
        assert!(changes(|key| key.env[0].1 = "b".to_owned()));
    }
}
