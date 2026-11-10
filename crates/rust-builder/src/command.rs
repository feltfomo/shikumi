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
    /// dependencies' build script runs, whose search paths this compile links with.
    pub link_search: Vec<String>,
    /// the package's source, which the builder links at [`SOURCE`] in its working directory so
    /// rustc reads it at the same path whatever store path it has: an incremental session is
    /// dropped when a source path it was made with changes.
    pub source: Option<String>,
    /// where rustc keeps its incremental session, if it keeps one.
    pub incremental: Option<String>,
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
    Compile(Compile),
    RunBuildScript(RunBuildScript),
}

const COMPILE: &str = "compile";
const RUN_BUILD_SCRIPT: &str = "run-build-script";
const STAGE: &str = "--stage";
const KIND: &str = "--kind";
const TARGET: &str = "--target";
const BUILD_SCRIPT: &str = "--build-script";
const LINK_SEARCH: &str = "--link-search";
const DEP: &str = "--dep";
const SOURCE_FLAG: &str = "--source";
const INCREMENTAL: &str = "--incremental";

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
                args.insert(0, COMPILE.to_owned());
            }
            Self::RunBuildScript(script) => {
                args.push(RUN_BUILD_SCRIPT.to_owned());
                for (links, run) in &script.deps {
                    args.extend([DEP.to_owned(), links.clone(), run.clone()]);
                }
            }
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
                while let Ok(flag) = next("a flag") {
                    match flag.as_str() {
                        STAGE => stage = Some(value(&STAGES, &next(STAGE)?, "stage")?),
                        KIND => kind = Some(value(&KINDS, &next(KIND)?, "kind")?),
                        TARGET => target = Some(next(TARGET)?),
                        BUILD_SCRIPT => build_script = Some(next(BUILD_SCRIPT)?),
                        LINK_SEARCH => link_search.push(next(LINK_SEARCH)?),
                        SOURCE_FLAG => source = Some(next(SOURCE_FLAG)?),
                        INCREMENTAL => incremental = Some(next(INCREMENTAL)?),
                        other => return Err(format!("unknown flag {other}")),
                    }
                }
                Ok(Self::Compile(Compile {
                    stage: stage.ok_or("no --stage")?,
                    kind: kind.ok_or("no --kind")?,
                    target: target.ok_or("no --target")?,
                    build_script,
                    link_search,
                    source,
                    incremental,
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
        let mut commands = vec![Command::RunBuildScript(RunBuildScript {
            deps: vec![("z".to_owned(), "/run/z".to_owned())],
        })];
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
        }));
        for command in commands {
            assert_eq!(Command::parse(&command.args()), Ok(command.clone()));
        }
        assert!(Command::parse(&["compile".to_owned(), "--stage".to_owned()]).is_err());
        assert!(Command::parse(&["link".to_owned()]).is_err());
    }
}
