//! the units a workspace builds, and each one's action: Cargo's unit graph made into the engine's
//! units, with a library's build unit split into a metadata unit and a codegen unit, paired, and a
//! registry crate's unpacking as a unit of its own. how they fit together is in
//! docs/explanation/architecture.md, under Language backends.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use shikumi_action::{Action, Family, Piece, Program, Template, Work};
use shikumi_derivation::{Sha256, StoreDir, StoreName, StorePath};
use shikumi_engine::{Pair, Plan, Unit};
use shikumi_rust_builder::{Command, Compile, Kind, RELEASED, RunBuildScript, SEPARATOR, Stage};

use crate::metadata::{Metadata, Package};
use crate::source::Source;
use crate::unit_graph::{GraphUnit, Mode, Profile, TargetKind, UnitGraph};
use crate::{BUILDER, Host, RustError, Toolchain};

/// every Rust unit's output family: Cargo's dev profile, without incremental state.
const FAMILY: &str = "rust-dev";

/// a workspace's units, ready for the engine.
#[derive(Debug)]
pub struct RustPlan {
    units: Vec<Unit>,
    pairs: Vec<Pair>,
    recipes: Vec<Recipe>,
    pub(crate) packages: Vec<Pkg>,
    /// the crates an editor sees, for rust-project.json.
    pub(crate) crates: Vec<ProjectCrate>,
    toolchain: Toolchain,
    dir: StoreDir,
    host: Host,
    /// the workspace's root directory on this machine, as Cargo names it.
    root: PathBuf,
    /// the NAR bytes planning sent to put the workspace's own sources in the store.
    source_bytes: u64,
}

/// a package as the plan builds it.
#[derive(Debug)]
pub(crate) struct Pkg {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) member: bool,
    pub(crate) source: PkgSource,
    /// the directory the package is in on this machine, for rust-project.json.
    pub(crate) disk: PathBuf,
    /// the path rustc names the package's directory by in what it writes: the same in any checkout.
    remap: String,
    declared: Vec<String>,
    links: Option<String>,
    pub(crate) env: Vec<(String, String)>,
    /// the package's name, version and origin, which every one of its units' hashes start from.
    identity: String,
}

#[derive(Debug)]
pub(crate) enum PkgSource {
    Store {
        path: StorePath,
        rel: String,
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
    /// whether it's a binary target, which Cargo names to its compile with `CARGO_BIN_NAME`. an
    /// example links the same way and isn't named so.
    pub(crate) binary: bool,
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
    /// a library: the file a compile reads it from, and the name the code calls it by when direct.
    Library {
        file: String,
        direct: Option<String>,
    },
    /// a dependency's build script run, whose search paths a link takes.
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

/// the file a library's unit leaves, by what reads it.
fn library_file(crate_name: &str, kind: LibraryKind) -> String {
    match kind {
        LibraryKind::Metadata => format!("lib{crate_name}.rmeta"),
        LibraryKind::Rlib => format!("lib{crate_name}.rlib"),
        LibraryKind::ProcMacro => format!("lib{crate_name}.so"),
    }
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
/// 0.100.0 `fill_env`, `src/compiler/compilation.rs`); each is set, empty when absent.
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

/// whether a compile links, needing rlibs and a linker.
fn links(kind: Kind) -> bool {
    kind != Kind::Lib
}

/// what the plan grows as it's made.
struct Making<'a> {
    graph: &'a UnitGraph,
    host: &'a Host,
    packages: Vec<Pkg>,
    /// each graph unit's package.
    pkg_of: Vec<usize>,
    shapes: Vec<Shape>,
    made: Vec<Made>,
    /// each graph unit's `-C metadata`, filled dependencies first.
    hashes: Vec<String>,
    /// for each library's graph unit, every library it reaches: its own direct ones and theirs,
    /// stopping at proc macros, which a compile loads rather than reads through.
    reached: HashMap<usize, BTreeSet<usize>>,
    /// each library graph unit's package's build script run.
    run_of: HashMap<usize, usize>,
    units: Vec<Unit>,
    recipes: Vec<Recipe>,
    pairs: Vec<Pair>,
    crates: Vec<ProjectCrate>,
    /// each library graph unit's crate in `crates`.
    crate_of: HashMap<usize, usize>,
    names: HashSet<String>,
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
            crate_name: unit.target.name.replace('-', "_"),
            root: root.to_string_lossy().into_owned(),
            edition: unit.target.edition.clone(),
            binary: unit.target.is(TargetKind::Bin),
        })
    }

    /// `-C metadata` for a graph unit: its package's identity, target, mode, features and profile,
    /// the compiler, and its dependencies' hashes, as Cargo keys its own (Cargo 0.100.0
    /// `compute_metadata`, `src/compiler/build_runner/compilation_files.rs`). nothing in it
    /// depends on where the workspace is checked out, so neither do the symbols it names.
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
        Sha256::digest(text.as_bytes()).to_hex()
    }

    fn source_input(&self, inputs: &mut Inputs, pkg: usize) {
        if let PkgSource::Unit(unit) = self.packages[pkg].source {
            inputs.add(unit, Role::Source);
        }
    }

    /// the libraries a graph unit reads directly, with the names the code calls them by, and
    /// every library those reach.
    fn reach(&self, g: usize) -> (HashMap<usize, String>, BTreeSet<usize>) {
        let mut direct = HashMap::new();
        let mut reached = BTreeSet::new();
        for dep in &self.graph.units[g].dependencies {
            if let Made::Library { proc_macro, .. } = self.made[dep.index] {
                direct.insert(dep.index, dep.extern_crate_name.clone());
                reached.insert(dep.index);
                if !proc_macro {
                    reached.extend(self.reached.get(&dep.index).into_iter().flatten());
                }
            }
        }
        (direct, reached)
    }

    /// a compile's inputs from libraries: every library it reaches, their metadata when it
    /// doesn't link and their rlibs when it does, every proc macro among them, and the build
    /// script runs whose search paths a link needs. a library records the proc macros it used, so
    /// whatever loads it has to find those too.
    fn library_inputs(&self, inputs: &mut Inputs, g: usize, linking: bool) {
        let (direct, reached) = self.reach(g);
        for library in reached {
            let Made::Library {
                metadata,
                codegen,
                proc_macro,
            } = self.made[library]
            else {
                continue;
            };
            let crate_name = self.graph.units[library].target.name.replace('-', "_");
            let (unit, kind) = match (proc_macro, linking, metadata) {
                (true, _, _) => (codegen, LibraryKind::ProcMacro),
                (false, false, Some(metadata)) => (metadata, LibraryKind::Metadata),
                (false, _, _) => (codegen, LibraryKind::Rlib),
            };
            inputs.add(
                unit,
                Role::Library {
                    file: library_file(&crate_name, kind),
                    direct: direct.get(&library).cloned(),
                },
            );
            if linking && let Some(&run) = self.run_of.get(&library) {
                inputs.add(run, Role::LinkSearch);
            }
        }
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
                let what = What::RunBuildScript {
                    features: features.clone(),
                    profile: profile.clone(),
                };
                let name = self.name(g, "build-run");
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
                    self.pairs.push(Pair {
                        metadata,
                        codegen,
                        line: RELEASED.to_owned(),
                        file: library_file(&target.crate_name, LibraryKind::Metadata),
                    });
                    (Some(metadata), codegen)
                };
                let (_, reached) = self.reach(g);
                self.reached.insert(g, reached);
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

impl RustPlan {
    pub(crate) fn new(
        dir: &StoreDir,
        toolchain: Toolchain,
        host: Host,
        metadata: &Metadata,
        graph: &UnitGraph,
        mut sources: HashMap<String, Source>,
        source_bytes: u64,
    ) -> Result<Self, RustError> {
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
        let mut making = Making {
            graph,
            host: &host,
            packages: Vec::new(),
            pkg_of: Vec::with_capacity(graph.units.len()),
            shapes: graph.units.iter().map(shape).collect::<Result<_, _>>()?,
            made: vec![Made::Skipped; graph.units.len()],
            hashes: vec![String::new(); graph.units.len()],
            reached: HashMap::new(),
            run_of: HashMap::new(),
            units: Vec::new(),
            recipes: Vec::new(),
            pairs: Vec::new(),
            crates: Vec::new(),
            crate_of: HashMap::new(),
            names: HashSet::new(),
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
            let source = match sources.remove(id) {
                Some(Source::Store { path, rel }) => PkgSource::Store { path, rel },
                Some(Source::Crate { file }) => {
                    let name = format!("{}-{}-src", package.name, package.version);
                    making.names.insert(name.clone());
                    PkgSource::Unit(making.push(name, p, What::Unpack { file }, Inputs::default()))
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
            let origin = match (&source, member) {
                (PkgSource::Store { .. }, true) => "path",
                (PkgSource::Store { .. }, false) => "local",
                (PkgSource::Unit(_), _) => "registry",
            };
            making.packages.push(Pkg {
                name: package.name.clone(),
                version: package.version.clone(),
                member,
                source,
                remap: in_workspace
                    .unwrap_or_else(|| format!("{}-{}", package.name, package.version)),
                disk,
                declared: package.features.keys().cloned().collect(),
                links: package.links.clone(),
                env: package_env(package),
                identity: format!("{}\n{}\n{origin}", package.name, package.version),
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
        Ok(Self {
            units,
            pairs,
            recipes,
            packages,
            crates,
            toolchain,
            dir: dir.clone(),
            host,
            root: metadata.workspace_root.clone(),
            source_bytes,
        })
    }

    pub(crate) fn dir(&self) -> &StoreDir {
        &self.dir
    }

    /// the NAR bytes planning sent to put the workspace's own sources in the store; zero when the
    /// store had them all.
    pub fn source_bytes_sent(&self) -> u64 {
        self.source_bytes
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

impl Plan for RustPlan {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn pairs(&self) -> &[Pair] {
        &self.pairs
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        self.make(unit, inputs).map_err(|error| error.to_string())
    }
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

    /// the package's directory in the store, given the unit's inputs.
    fn source_dir(&self, recipe: &Recipe, inputs: &[StorePath]) -> String {
        match &self.packages[recipe.pkg].source {
            PkgSource::Store { path, rel } if rel.is_empty() => self.display(path),
            PkgSource::Store { path, rel } => format!("{}/{rel}", self.display(path)),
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

    /// the store path rustc's paths are remapped from, and to: the root of what was added, which
    /// for a package with files from outside its directory is above it, named by its place
    /// relative to the workspace's root.
    fn remap(&self, recipe: &Recipe, inputs: &[StorePath]) -> (String, String) {
        let pkg = &self.packages[recipe.pkg];
        match &pkg.source {
            PkgSource::Store { path, rel } => {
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
        let family = Family::new(FAMILY).expect("the Rust family's name is a family name");
        let system = self.toolchain.system.clone();
        let action = match &recipe.what {
            What::Unpack { file } => Action::new(
                name,
                family,
                Work::Compile,
                system,
                Program {
                    package: self.toolchain.tar.clone(),
                    path: "bin/tar".to_owned(),
                },
            )
            .arg("--extract")
            .arg("--gzip")
            .arg("--file")
            .arg(Template::text(self.display(file)))
            .arg("--strip-components=1")
            .arg(Template::new(vec![
                Piece::Text("--one-top-level=".to_owned()),
                Piece::Output,
            ]))
            .env(
                "PATH",
                Template::text(format!("{}/bin", self.display(&self.toolchain.gzip))),
            )?
            .input(file.clone())
            .input(self.toolchain.gzip.clone()),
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
                    system,
                    builder(&self.toolchain),
                );
                for arg in command.args() {
                    action = action.arg(Template::text(arg));
                }
                action = action.arg(SEPARATOR).arg(Template::text(format!(
                    "{}/build_script_build",
                    self.display(script)
                )));
                for (variable, value) in self.build_script_env(recipe, inputs, features, profile) {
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
                let action = Action::new(name, family, work, system, builder(&self.toolchain));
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
        let command = Command::Compile(Compile {
            stage: *stage,
            kind,
            target: target.name.clone(),
            build_script,
            link_search,
        });
        let on = |set: bool| if set { "on" } else { "off" };
        let (from, to) = self.remap(recipe, inputs);
        let mut args = command.args();
        args.extend([
            SEPARATOR.to_owned(),
            self.toolchain.rustc_program(&self.dir),
            "--crate-name".to_owned(),
            target.crate_name.clone(),
            format!("--edition={}", target.edition),
            format!("{source}/{}", target.root),
        ]);
        let shape: &[&str] = match kind {
            Kind::Lib => &["--crate-type=lib", "--emit=dep-info,metadata,link"],
            Kind::ProcMacro => &["--crate-type=proc-macro", "--emit=dep-info,link"],
            Kind::Bin | Kind::BuildScript => &["--crate-type=bin", "--emit=dep-info,link"],
            Kind::Test => &["--test", "--emit=dep-info,link"],
        };
        args.extend(shape.iter().map(|arg| (*arg).to_owned()));
        args.extend([
            "--error-format=json".to_owned(),
            "--json=artifacts".to_owned(),
            format!("-Copt-level={}", profile.opt_level),
            format!("-Cdebuginfo={}", debuginfo(&profile.debuginfo)),
            format!("-Cdebug-assertions={}", on(profile.debug_assertions)),
            format!("-Coverflow-checks={}", on(profile.overflow_checks)),
            "-Cembed-bitcode=no".to_owned(),
            format!("-Cmetadata={}", &metadata[..16]),
            format!("--remap-path-prefix={from}={to}"),
            "--remap-path-scope=all".to_owned(),
        ]);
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
        let mut search = BTreeSet::new();
        let mut env = self.package_env(recipe, &source);
        for (role, input) in recipe.roles.iter().zip(inputs) {
            let at = self.display(input);
            match role {
                Role::Library { file, direct } => {
                    if let Some(direct) = direct {
                        args.push("--extern".to_owned());
                        args.push(format!("{direct}={at}/{file}"));
                    }
                    search.insert(at);
                }
                Role::Bin(bin) => {
                    env.insert(
                        format!("CARGO_BIN_EXE_{bin}"),
                        format!("{at}/{}", bin.replace('-', "_")),
                    );
                }
                _ => {}
            }
        }
        for at in search {
            args.push("-L".to_owned());
            args.push(format!("dependency={at}"));
        }
        if links(kind) {
            args.push(format!("-Clinker={}", self.toolchain.cc_program(&self.dir)));
            action = action
                .input(self.toolchain.cc.clone())
                .input(self.toolchain.bintools.clone());
        }
        env.insert("CARGO_CRATE_NAME".to_owned(), target.crate_name.clone());
        if pkg.member {
            env.insert("CARGO_PRIMARY_PACKAGE".to_owned(), "1".to_owned());
        }
        if kind == Kind::Bin && target.binary {
            env.insert("CARGO_BIN_NAME".to_owned(), target.name.clone());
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

    /// what Cargo gives a build script it runs (Cargo 0.100.0 `build_work`,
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
        // the jobserver the builder hands the script bounds its parallelism; this only names a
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
        env.insert("RUSTC".to_owned(), self.toolchain.rustc_program(&self.dir));
        env.insert("CARGO_ENCODED_RUSTFLAGS".to_owned(), String::new());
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
