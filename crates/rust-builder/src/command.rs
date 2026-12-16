//! the builder's command line: what the backend asks it to do, as one typed record per mode, each
//! rendered to arguments by the backend and parsed back by the builder through the same tables.
//! the program the builder runs, and its own arguments, follow [`SEPARATOR`].

/// what separates the builder's arguments from the program it runs.
pub const SEPARATOR: &str = "--";

/// whether a compile stops at its `.rmeta` or finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Metadata,
    Full,
}

/// the kind of target a compile makes, which decides the link arguments it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Lib,
    ProcMacro,
    Bin,
    Test,
    BuildScript,
}

const STAGES: [(Stage, &str); 2] = [(Stage::Metadata, "metadata"), (Stage::Full, "full")];
const KINDS: [(Kind, &str); 5] = [
    (Kind::Lib, "lib"),
    (Kind::ProcMacro, "proc-macro"),
    (Kind::Bin, "bin"),
    (Kind::Test, "test"),
    (Kind::BuildScript, "build-script"),
];

fn word<T: Copy + PartialEq>(table: &[(T, &'static str)], value: T) -> &'static str {
    table
        .iter()
        .find(|(v, _)| *v == value)
        .map(|(_, word)| *word)
        .expect("every value has its word in its table")
}

fn value<T: Copy>(table: &[(T, &'static str)], word: &str, what: &str) -> Result<T, String> {
    table
        .iter()
        .find(|(_, w)| *w == word)
        .map(|(v, _)| *v)
        .ok_or_else(|| format!("unknown {what} {word}"))
}

/// a rustc compile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compile {
    pub stage: Stage,
    pub kind: Kind,
    /// the target's name, which `rustc-link-arg-bin` names.
    pub target: String,
    /// the package's own build script run, whose directives this compile takes.
    pub build_script: Option<String>,
    /// its direct libraries' build script runs, whose search paths this compile links with
    /// beside those its libraries' nodes name.
    pub link_search: Vec<String>,
    /// the package's source, which the builder links at [`SOURCE`] in its working directory so
    /// rustc reads it at the same path whatever store path it has: an incremental session is
    /// dropped when a source path it was made with changes.
    pub source: Option<String>,
    /// where rustc keeps its incremental session, if it keeps one.
    pub incremental: Option<String>,
    /// each library the compile reads directly, by the path rustc is given it at, named for its
    /// unit, with the input that path shows: the owned sandbox binds it there before the builder
    /// starts, and under a derivation the builder makes it a link to the input.
    pub libraries: Vec<(String, String)>,
    /// the [`crate::Node`] of each direct library that has one, by store path: the builder
    /// gives rustc every library they reach as it gives the direct ones.
    pub nodes: Vec<String>,
    /// the rpath a link takes when no build script names a library or a search directory for
    /// it, which the builder gives itself in place of the linker wrapper's search.
    pub rpath: Option<Rpath>,
}

/// the rpath the toolchain's wrapped linker gives a link that names no library of its own, and
/// the variable that turns the wrapper's own search off. the wrapper (nixpkgs' bintools
/// ld-wrapper) otherwise starts a `realpath -s` for every `-L` directory of every link, and keeps
/// only the store directories holding a library the link names; with no build script's library
/// or directory in a link, those are the toolchain's own, the same for every link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rpath {
    pub switch: String,
    pub dirs: Vec<String>,
}

impl Rpath {
    /// gives `command`, a rustc that links, this rpath and turns the wrapper's search off.
    pub fn give(&self, command: &mut std::process::Command) {
        command.env(&self.switch, "1");
        for dir in &self.dirs {
            command.arg(format!("-Clink-arg=-Wl,-rpath,{dir}"));
        }
    }
}

/// where in its working directory the builder links a compile's source.
pub const SOURCE: &str = "source";

/// a compiled build script's run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunBuildScript {
    /// each dependency's `links` name with its build script run.
    pub deps: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// runs rustc and puts what it wrote in place.
    Compile(Compile),
    /// runs a compiled build script with `OUT_DIR` inside the output and records the directives
    /// it printed.
    RunBuildScript(RunBuildScript),
    /// runs the program with the builder's own stdout and stderr and exits as it did, holding
    /// them open until the program has exited. a daemon takes EOF on a builder's log for its end
    /// and kills it, and GNU tar closes its stdout and stderr just before it exits, so tar run as
    /// the builder itself is killed whenever that kill lands in the gap.
    Wait,
}

const COMPILE: &str = "compile";
const RUN_BUILD_SCRIPT: &str = "run-build-script";
const WAIT: &str = "wait";
const STAGE: &str = "--stage";
const KIND: &str = "--kind";
const TARGET: &str = "--target";
const BUILD_SCRIPT: &str = "--build-script";
const LINK_SEARCH: &str = "--link-search";
const DEP: &str = "--dep";
const SOURCE_FLAG: &str = "--source";
const INCREMENTAL: &str = "--incremental";
const LIBRARY: &str = "--library";
const NODE: &str = "--node";
const RPATH_SWITCH: &str = "--rpath-switch";
const RPATH: &str = "--rpath";

impl Command {
    /// the builder's arguments, up to the separator.
    pub fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        let mut push = |flag: &str, value: &str| {
            args.push(flag.to_owned());
            args.push(value.to_owned());
        };
        match self {
            Self::Compile(compile) => {
                push(STAGE, word(&STAGES, compile.stage));
                push(KIND, word(&KINDS, compile.kind));
                push(TARGET, &compile.target);
                if let Some(run) = &compile.build_script {
                    push(BUILD_SCRIPT, run);
                }
                for run in &compile.link_search {
                    push(LINK_SEARCH, run);
                }
                if let Some(source) = &compile.source {
                    push(SOURCE_FLAG, source);
                }
                if let Some(dir) = &compile.incremental {
                    push(INCREMENTAL, dir);
                }
                for (path, input) in &compile.libraries {
                    args.extend([LIBRARY.to_owned(), path.clone(), input.clone()]);
                }
                for node in &compile.nodes {
                    args.extend([NODE.to_owned(), node.clone()]);
                }
                if let Some(rpath) = &compile.rpath {
                    args.extend([RPATH_SWITCH.to_owned(), rpath.switch.clone()]);
                    for dir in &rpath.dirs {
                        args.extend([RPATH.to_owned(), dir.clone()]);
                    }
                }
                args.insert(0, COMPILE.to_owned());
            }
            Self::RunBuildScript(script) => {
                args.push(RUN_BUILD_SCRIPT.to_owned());
                for (links, run) in &script.deps {
                    args.extend([DEP.to_owned(), links.clone(), run.clone()]);
                }
            }
            Self::Wait => args.push(WAIT.to_owned()),
        }
        args
    }

    /// reads what [`Command::args`] wrote.
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let (mode, rest) = args.split_first().ok_or("no mode")?;
        let mut rest = rest.iter();
        let mut next = |flag: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match mode.as_str() {
            COMPILE => {
                let (mut stage, mut kind, mut target) = (None, None, None);
                let (mut build_script, mut link_search) = (None, Vec::new());
                let (mut source, mut incremental) = (None, None);
                let (mut libraries, mut nodes) = (Vec::new(), Vec::new());
                let (mut switch, mut dirs) = (None, Vec::new());
                while let Ok(flag) = next("a flag") {
                    match flag.as_str() {
                        STAGE => stage = Some(value(&STAGES, &next(STAGE)?, "stage")?),
                        KIND => kind = Some(value(&KINDS, &next(KIND)?, "kind")?),
                        TARGET => target = Some(next(TARGET)?),
                        BUILD_SCRIPT => build_script = Some(next(BUILD_SCRIPT)?),
                        LINK_SEARCH => link_search.push(next(LINK_SEARCH)?),
                        SOURCE_FLAG => source = Some(next(SOURCE_FLAG)?),
                        INCREMENTAL => incremental = Some(next(INCREMENTAL)?),
                        LIBRARY => libraries.push((next(LIBRARY)?, next(LIBRARY)?)),
                        NODE => nodes.push(next(NODE)?),
                        RPATH_SWITCH => switch = Some(next(RPATH_SWITCH)?),
                        RPATH => dirs.push(next(RPATH)?),
                        other => return Err(format!("unknown flag {other}")),
                    }
                }
                let rpath = match switch {
                    Some(switch) => Some(Rpath { switch, dirs }),
                    None if dirs.is_empty() => None,
                    None => return Err(format!("{RPATH} without {RPATH_SWITCH}")),
                };
                Ok(Self::Compile(Compile {
                    stage: stage.ok_or("no --stage")?,
                    kind: kind.ok_or("no --kind")?,
                    target: target.ok_or("no --target")?,
                    build_script,
                    link_search,
                    source,
                    incremental,
                    libraries,
                    nodes,
                    rpath,
                }))
            }
            RUN_BUILD_SCRIPT => {
                let mut deps = Vec::new();
                while let Ok(flag) = next("a flag") {
                    if flag != DEP {
                        return Err(format!("unknown flag {flag}"));
                    }
                    deps.push((next(DEP)?, next(DEP)?));
                }
                Ok(Self::RunBuildScript(RunBuildScript { deps }))
            }
            WAIT => match next("a flag") {
                Ok(flag) => Err(format!("unknown flag {flag}")),
                Err(_) => Ok(Self::Wait),
            },
            other => Err(format!("unknown mode {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // the backend writes these and the builder reads them, so every mode, stage, kind and flag
    // reads back as it was written.
    #[test]
    fn every_command_reads_back_as_written() {
        let mut commands = vec![
            Command::RunBuildScript(RunBuildScript {
                deps: vec![("z".to_owned(), "/run/z".to_owned())],
            }),
            Command::Wait,
        ];
        for (stage, _) in STAGES {
            for (kind, _) in KINDS {
                commands.push(Command::Compile(Compile {
                    stage,
                    kind,
                    target: "t".to_owned(),
                    build_script: Some("/run/own".to_owned()),
                    link_search: vec!["/run/a".to_owned(), "/run/b".to_owned()],
                    source: Some("/run/src".to_owned()),
                    incremental: Some("/build/incremental".to_owned()),
                    libraries: vec![
                        ("/s/.shikumi-a".to_owned(), "/s/x-a".to_owned()),
                        ("/s/.shikumi-b".to_owned(), "/s/y-b".to_owned()),
                    ],
                    nodes: vec!["/s/n-a-node".to_owned(), "/s/m-b-node".to_owned()],
                    rpath: Some(Rpath {
                        switch: "NIX_DONT_SET_RPATH_x".to_owned(),
                        dirs: vec!["/s/c/lib".to_owned(), "/s/g/lib".to_owned()],
                    }),
                }));
            }
        }
        commands.push(Command::Compile(Compile {
            stage: Stage::Full,
            kind: Kind::Lib,
            target: "t".to_owned(),
            build_script: None,
            link_search: Vec::new(),
            source: None,
            incremental: None,
            libraries: Vec::new(),
            nodes: Vec::new(),
            rpath: None,
        }));
        for command in commands {
            assert_eq!(Command::parse(&command.args()), Ok(command.clone()));
        }
        assert!(Command::parse(&["compile".to_owned(), "--stage".to_owned()]).is_err());
        // a directory with no switch to say whose rpath it is would be given to rustc with the
        // wrapper's search still on, and so twice.
        let lone = [
            "compile", "--stage", "full", "--kind", "bin", "--target", "t", "--rpath", "/s",
        ];
        assert!(Command::parse(&lone.map(str::to_owned)).is_err());
        assert!(Command::parse(&["link".to_owned()]).is_err());
        assert!(Command::parse(&["wait".to_owned(), "--stage".to_owned()]).is_err());
    }
}
